// SPDX-License-Identifier: LicenseRef-Blockscout

use std::collections::HashSet;

use alloy::{
    primitives::{Address, B256, Bytes, ChainId, U256, keccak256},
    sol_types::SolValue,
};
use anyhow::{Context, Result};
use chrono::NaiveDateTime;
use interchain_indexer_entity::sea_orm_active_enums::MessageStatus;
use serde::{Deserialize, Serialize};

use crate::{message_buffer::Key, protocol_metadata::OpInteropEventState};

/// Where a log was observed. Everything here comes from the `eth_getLogs`
/// row itself: this indexer fetches no receipt and no block header.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LogRef {
    pub(crate) chain_id: ChainId,
    pub(crate) block_number: u64,
    pub(crate) block_hash: B256,
    pub(crate) block_timestamp: NaiveDateTime,
    pub(crate) transaction_hash: B256,
    /// Block-level log index.
    pub(crate) log_index: u64,
}

impl LogRef {
    /// Block hash plus block-level index identifies one log.
    fn is_same_log(&self, other: &Self) -> bool {
        self.block_hash == other.block_hash && self.log_index == other.log_index
    }
}

/// The `SentMessage` half of a message, observed on the source chain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SourceLeg {
    pub(crate) log: LogRef,
    pub(crate) destination_chain_id: ChainId,
    /// Full versioned `uint256` nonce as emitted.
    pub(crate) nonce: U256,
    /// `msg.sender` of `sendMessage` -- a contract for most traffic, and
    /// never the transaction origin (no transaction is fetched).
    pub(crate) sender: Address,
    pub(crate) target: Address,
    pub(crate) message: Bytes,
    /// The identity of the message; see [`message_hash`].
    pub(crate) message_hash: B256,
    /// Hash of this `SentMessage` *log*; see [`payload_hash`]. An attribute
    /// and a cross-check input, never a key.
    pub(crate) payload_hash: B256,
    /// Journal state of this log. Payloads stored before the overlay have none:
    /// they were read at or below the confirmation tag.
    #[serde(default)]
    pub(crate) state: OpInteropEventState,
    /// The relay deadline: this log's block timestamp plus the configured
    /// expiry window, set at ingestion. A valid relay has
    /// `exec_ts <= expiry_deadline`. Payloads stored before slice 7 have none.
    #[serde(default)]
    pub(crate) expiry_deadline: Option<NaiveDateTime>,
    /// The leg's block is final and checked against the final chain (ADR-025).
    /// Set by `Message::mark_final` or `Message::settle_range`, meaningful only
    /// with `Confirmed`. Absent in payloads stored before ADR-025: they read as
    /// not final.
    #[serde(default)]
    pub(crate) finalized: bool,
}

/// A `MessageExpired` log of the source chain: the on-chain proof of the
/// terminal `expired` status (ADR-023).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExpiryFact {
    pub(crate) log: LogRef,
    pub(crate) message_hash: B256,
    /// The destination's `block.timestamp` the exporter stamped.
    pub(crate) undelivered_at: U256,
}

/// A `RefundETH` log of the source chain's `SuperchainETHBridge`: an attribute
/// of an expired message, never a status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RefundFact {
    pub(crate) log: LogRef,
    pub(crate) message_hash: B256,
    /// `RefundETH.from`: the refunded account.
    pub(crate) from: Address,
    pub(crate) amount: U256,
}

/// An `UndeliveredMessageExported` log of the destination chain. Ledger only:
/// it takes its fields as arguments and can name a message that does not exist.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ExportedEvent {
    pub(super) log: LogRef,
    pub(super) message_hash: B256,
    pub(super) source: U256,
    pub(super) source_messenger: Address,
    pub(super) undelivered_at: U256,
}

/// The late lifecycle events of a transaction, each written to the ledger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LifecycleEvent {
    Expired(ExpiryFact),
    Refund(RefundFact),
    Exported(ExportedEvent),
}

impl LifecycleEvent {
    pub(super) fn log(&self) -> &LogRef {
        match self {
            Self::Expired(fact) => &fact.log,
            Self::Refund(fact) => &fact.log,
            Self::Exported(event) => &event.log,
        }
    }

    pub(super) fn message_hash(&self) -> B256 {
        match self {
            Self::Expired(fact) => fact.message_hash,
            Self::Refund(fact) => fact.message_hash,
            Self::Exported(event) => event.message_hash,
        }
    }
}

/// One `CrossL2Inbox.ExecutingMessage` log: the on-chain `Identifier`
/// verbatim, plus where the log itself was seen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExecutingLeg {
    pub(crate) log: LogRef,
    /// `ExecutingMessage.msgHash`: the payload hash of the source log, **not**
    /// the message hash.
    pub(crate) msg_hash: B256,
    pub(crate) origin: Address,
    pub(crate) source_chain_id: U256,
    pub(crate) source_block_number: U256,
    pub(crate) source_log_index: U256,
    pub(crate) source_timestamp: U256,
}

/// The destination `RelayETH` log paired with a relay by position. A
/// diagnostic cross-check input, never an outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RelayEth {
    pub(crate) from: Address,
    pub(crate) to: Address,
    pub(crate) amount: U256,
    pub(crate) source: U256,
}

/// The `RelayedMessage` half of a message, observed on the destination chain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DestinationLeg {
    pub(crate) log: LogRef,
    pub(crate) source_chain_id: ChainId,
    pub(crate) nonce: U256,
    /// The event's third topic.
    pub(crate) message_hash: B256,
    pub(crate) return_data_hash: B256,
    /// Legacy single slot, written by the positional pairing of payloads
    /// stored before raw executions were indexed. Read as one more candidate;
    /// new code always writes `None`.
    pub(crate) executing: Option<ExecutingLeg>,
    /// Every messenger-origin `ExecutingMessage` of this relay's window whose
    /// `id.chainId` is the relay's source, ascending by log index. The one
    /// that delivered the message is chosen at consolidation, by content.
    /// Absent in payloads stored before raw executions were indexed.
    #[serde(default)]
    pub(crate) executing_candidates: Vec<ExecutingLeg>,
    /// The `RelayETH` of the same relay group, if any. Absent in payloads
    /// stored before ETH transfers were read.
    #[serde(default)]
    pub(crate) relay_eth: Option<RelayEth>,
    /// Journal state of this log; see [`SourceLeg::state`].
    #[serde(default)]
    pub(crate) state: OpInteropEventState,
    /// See [`SourceLeg::finalized`].
    #[serde(default)]
    pub(crate) finalized: bool,
}

impl DestinationLeg {
    /// The new candidates, then the legacy slot.
    pub(crate) fn candidates(&self) -> impl Iterator<Item = &ExecutingLeg> {
        self.executing_candidates
            .iter()
            .chain(self.executing.as_ref())
    }
}

/// Persisted as JSON in `pending_messages.payload`. Any field added later
/// must be `#[serde(default)]` and come with a test that an old-form payload
/// still deserializes: a payload that fails to deserialize fails the block
/// that touched it, forever.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Message {
    /// Every distinct `SentMessage` log seen for this message, by
    /// `(block_hash, log_index)`, in arrival order: a re-included source is a
    /// second candidate. Payloads stored before the overlay hold one `source`
    /// object (or `null`) here.
    #[serde(default, alias = "source", deserialize_with = "one_or_many")]
    pub(crate) sources: Vec<SourceLeg>,
    /// The same for `RelayedMessage` logs (a re-relay after a retraction).
    #[serde(default, alias = "destination", deserialize_with = "one_or_many")]
    pub(crate) destinations: Vec<DestinationLeg>,
    /// Proof, put in by the expiry job, that a destination clock passed this
    /// message's deadline (ADR-023): the confirmed and final frontier (a
    /// confirmed fact), or the overlay's coverage clock above it (a provisional
    /// fact).
    /// The fold reads it. Stored only when it proves expiry
    /// (`prove_clock_expiry`); a provisional fact is replaced by a confirmed
    /// one (the upgrade); never cleared.
    #[serde(default)]
    pub(crate) clock_expiry: Option<ClockExpiry>,
    /// The on-chain `MessageExpired` of this message, from a read at or below
    /// the final frontier.
    #[serde(default)]
    pub(crate) expired_onchain: Option<ExpiryFact>,
    /// The `RefundETH` of this message, from a read at or below the final
    /// frontier.
    #[serde(default)]
    pub(crate) refund: Option<RefundFact>,
}

/// Proof, set by the expiry job, that a destination clock passed this
/// message's deadline with no relay in the entry: the destination's confirmed
/// and final frontier (ADR-025), or (provisional) the overlay's coverage clock
/// above it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ClockExpiry {
    pub(crate) frontier_block: u64,
    pub(crate) frontier_timestamp: NaiveDateTime,
    /// Proven by the overlay's coverage clock, above the destination's
    /// confirmed and final frontier: the entry is `expired` but not final until a
    /// confirmed fact replaces it (ADR-023). Payloads stored before this field
    /// have none and read as `false`: those facts were all proven by the
    /// confirmed frontier.
    #[serde(default)]
    pub(crate) provisional: bool,
}

/// `null` -> empty, an object -> one element, an array -> as is.
fn one_or_many<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany<T> {
        Many(Vec<T>),
        One(T),
    }
    Ok(match Option::<OneOrMany<T>>::deserialize(deserializer)? {
        None => Vec::new(),
        Some(OneOrMany::One(leg)) => vec![leg],
        Some(OneOrMany::Many(legs)) => legs,
    })
}

/// What applying a leg did. Returned, not raised: none of these is an error,
/// and the caller decides what to count and log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LegOutcome {
    /// The side was empty; the leg is its first candidate.
    Set,
    /// The side already holds this very log; data overwritten (identical),
    /// state unchanged.
    Unchanged,
    /// The side held this log as provisional or retracted; it is confirmed now.
    Confirmed,
    /// A different log for a side that already holds one: a re-inclusion, a
    /// re-relay, or two hashes at one height. Added as a candidate.
    Added,
    /// A second confirmed log for a side that already holds a confirmed one.
    /// Impossible on a canonical chain (nonces are unique per source, the
    /// messenger rejects a second relay). Also seen after an L1 reorg, until
    /// the finality reader retracts the orphan. Added and reported.
    DuplicateLeg,
    /// A leg with another message hash under the same 64-bit key. Dropped.
    KeyCollision,
}

/// What the apply and retract rules need from either side's leg.
trait Leg {
    fn log(&self) -> &LogRef;
    fn state(&self) -> OpInteropEventState;
    fn set_state(&mut self, state: OpInteropEventState);
    fn finalized(&self) -> bool;
    fn set_finalized(&mut self, finalized: bool);
    fn message_hash(&self) -> B256;
}

impl Leg for SourceLeg {
    fn log(&self) -> &LogRef {
        &self.log
    }
    fn state(&self) -> OpInteropEventState {
        self.state
    }
    fn set_state(&mut self, state: OpInteropEventState) {
        self.state = state;
    }
    fn finalized(&self) -> bool {
        self.finalized
    }
    fn set_finalized(&mut self, finalized: bool) {
        self.finalized = finalized;
    }
    fn message_hash(&self) -> B256 {
        self.message_hash
    }
}

impl Leg for DestinationLeg {
    fn log(&self) -> &LogRef {
        &self.log
    }
    fn state(&self) -> OpInteropEventState {
        self.state
    }
    fn set_state(&mut self, state: OpInteropEventState) {
        self.state = state;
    }
    fn finalized(&self) -> bool {
        self.finalized
    }
    fn set_finalized(&mut self, finalized: bool) {
        self.finalized = finalized;
    }
    fn message_hash(&self) -> B256 {
        self.message_hash
    }
}

/// The apply rule of one side, the same as the ledger upsert's: an incoming
/// `confirmed` always wins, over `retracted` too (the fork flipped back and the
/// block was read again); any other incoming state moves a provisional
/// candidate only. A confirmed read cannot revive a leg the finality reader
/// retracted: at or below the final frontier it is checked against the final
/// chain first (ADR-025, I2).
fn apply_leg<L: Leg>(candidates: &mut Vec<L>, mut leg: L) -> LegOutcome {
    if let Some(held) = candidates
        .iter_mut()
        .find(|held| held.log().is_same_log(leg.log()))
    {
        let held_state = held.state();
        let state = match (held_state, leg.state()) {
            (_, OpInteropEventState::Confirmed) => OpInteropEventState::Confirmed,
            (OpInteropEventState::Provisional, incoming) => incoming,
            (held, _) => held,
        };
        leg.set_state(state);
        // A replay never clears the final flag.
        leg.set_finalized(held.finalized());
        *held = leg;
        return if held_state != OpInteropEventState::Confirmed
            && state == OpInteropEventState::Confirmed
        {
            LegOutcome::Confirmed
        } else {
            LegOutcome::Unchanged
        };
    }
    if candidates.is_empty() {
        candidates.push(leg);
        return LegOutcome::Set;
    }
    let second_confirmed = leg.state() == OpInteropEventState::Confirmed
        && candidates
            .iter()
            .any(|held| held.state() == OpInteropEventState::Confirmed);
    candidates.push(leg);
    if second_confirmed {
        LegOutcome::DuplicateLeg
    } else {
        LegOutcome::Added
    }
}

/// The apply rule of a single-slot fact: `Set` when empty, `Unchanged` for the
/// same log, otherwise the first log in content order (block number, log
/// index, block hash) stays and the call reports `DuplicateLeg`.
fn apply_fact<F>(slot: &mut Option<F>, fact: F, log_of: fn(&F) -> &LogRef) -> LegOutcome {
    let Some(held) = slot.as_ref() else {
        *slot = Some(fact);
        return LegOutcome::Set;
    };
    if log_of(held).is_same_log(log_of(&fact)) {
        return LegOutcome::Unchanged;
    }
    let content_order = |log: &LogRef| (log.block_number, log.log_index, log.block_hash);
    if content_order(log_of(&fact)) < content_order(log_of(held)) {
        *slot = Some(fact);
    }
    LegOutcome::DuplicateLeg
}

fn retract_legs<L: Leg>(candidates: &mut [L], logs: &[(B256, u64)]) -> bool {
    let mut changed = false;
    for leg in candidates.iter_mut().filter(|leg| {
        logs.iter().any(|(block_hash, log_index)| {
            leg.log().block_hash == *block_hash && leg.log().log_index == *log_index
        })
    }) {
        match leg.state() {
            OpInteropEventState::Provisional => {
                leg.set_state(OpInteropEventState::Retracted);
                changed = true;
            }
            OpInteropEventState::Confirmed => {
                // Rare: the row was confirmed after the sweep selected it (a
                // retry, or the finality reader). The sweep's ledger step skips
                // it too.
                tracing::warn!(
                    block_hash = %leg.log().block_hash,
                    log_index = leg.log().log_index,
                    "retraction names a confirmed OP interop leg; leaving it confirmed"
                );
            }
            OpInteropEventState::Retracted => {}
        }
    }
    changed
}

fn mark_final_legs<L: Leg>(candidates: &mut [L], final_frontier: &impl Fn(ChainId) -> u64) -> bool {
    let mut changed = false;
    for leg in candidates
        .iter_mut()
        .filter(|leg| leg.state() == OpInteropEventState::Confirmed && !leg.finalized())
    {
        if leg.log().block_number <= final_frontier(leg.log().chain_id) {
            leg.set_finalized(true);
            changed = true;
        }
    }
    changed
}

/// The final chain's verdict on one range of one chain (ADR-025).
pub(super) struct FinalRange<'a> {
    pub(super) chain_id: ChainId,
    pub(super) from: u64,
    pub(super) to: u64,
    /// `(block_hash, log_index)` of every log of the range on the final chain.
    pub(super) canonical: &'a HashSet<(B256, u64)>,
}

fn settle_legs<L: Leg>(candidates: &mut [L], range: &FinalRange<'_>) -> bool {
    let mut changed = false;
    for leg in candidates.iter_mut().filter(|leg| {
        leg.log().chain_id == range.chain_id
            && (range.from..=range.to).contains(&leg.log().block_number)
    }) {
        let (state, finalized) = if range
            .canonical
            .contains(&(leg.log().block_hash, leg.log().log_index))
        {
            (OpInteropEventState::Confirmed, true)
        } else {
            (OpInteropEventState::Retracted, false)
        };
        if leg.state() != state || leg.finalized() != finalized {
            leg.set_state(state);
            leg.set_finalized(finalized);
            changed = true;
        }
    }
    changed
}

impl Message {
    /// Applies the final chain's verdict to every leg of `range.chain_id` with
    /// a block in the range, from any state: a canonical log is `Confirmed` and
    /// final, any other is `Retracted`. Facts and the clock fact are untouched.
    /// One mutation of the whole entry, so a moved source is never seen as
    /// `invalidated`. Unlike [`Self::retract`], it moves confirmed legs.
    /// Returns whether anything changed.
    pub(super) fn settle_range(&mut self, range: &FinalRange<'_>) -> bool {
        let sources = settle_legs(&mut self.sources, range);
        let destinations = settle_legs(&mut self.destinations, range);
        sources || destinations
    }

    /// The one rule of the final flag (ADR-025): a confirmed leg at or below the
    /// final frontier of its own chain is final. Returns whether a flag was set.
    /// Never clears one.
    pub(super) fn mark_final(&mut self, final_frontier: impl Fn(ChainId) -> u64) -> bool {
        let sources = mark_final_legs(&mut self.sources, &final_frontier);
        let destinations = mark_final_legs(&mut self.destinations, &final_frontier);
        sources || destinations
    }

    /// The buffer key's `message_id` of this entry, from the hash of any leg it
    /// holds; `None` for an entry with no leg (it never had a source, so it
    /// never had an expiry item).
    pub(crate) fn message_id(&self, bridge_id: i32) -> Option<i64> {
        let hash = self.held_message_hash()?;
        key_from_message_hash(&hash, bridge_id)
            .ok()
            .map(|key| key.message_id)
    }

    /// The message hash of whichever leg the entry already holds.
    fn held_message_hash(&self) -> Option<B256> {
        self.sources
            .first()
            .map(Leg::message_hash)
            .or_else(|| self.destinations.first().map(Leg::message_hash))
    }

    fn collides_with(&self, message_hash: B256) -> bool {
        self.held_message_hash()
            .is_some_and(|held| held != message_hash)
    }

    pub(crate) fn apply_source(&mut self, leg: SourceLeg) -> LegOutcome {
        if self.collides_with(leg.message_hash) {
            return LegOutcome::KeyCollision;
        }
        apply_leg(&mut self.sources, leg)
    }

    pub(crate) fn apply_destination(&mut self, leg: DestinationLeg) -> LegOutcome {
        if self.collides_with(leg.message_hash) {
            return LegOutcome::KeyCollision;
        }
        apply_leg(&mut self.destinations, leg)
    }

    /// Marks every provisional candidate on either side whose
    /// `(block_hash, log_index)` is in `logs` as retracted. A matching confirmed
    /// candidate is left as is. Returns whether anything changed.
    pub(crate) fn retract(&mut self, logs: &[(B256, u64)]) -> bool {
        let sources = retract_legs(&mut self.sources, logs);
        let destinations = retract_legs(&mut self.destinations, logs);
        sources || destinations
    }

    /// Puts the clock fact in when it proves expiry now: the entry folds to
    /// `expired` with it and did not before (ADR-023). Returns whether the
    /// entry changed.
    ///
    /// A fact that proves nothing is not stored, so an entry that cannot
    /// expire yet (a provisional source, a relay read but not flushed) is
    /// left as it is and not re-versioned on every tick; a later tick proves
    /// it with a later frontier. A held fact is replaced by one that proves
    /// expiry: a source retracted and re-included later has a later
    /// deadline, which the first frontier may not pass.
    ///
    /// | Entry before | Fact given | Result |
    /// | --- | --- | --- |
    /// | not `expired` | proves expiry (either kind) | stored (replaces a held one), `true` |
    /// | not `expired` | proves nothing yet | unchanged, `false` |
    /// | `expired` by a provisional fact only | confirmed, proves | replaced (the upgrade), `true` |
    /// | `expired` by a provisional fact only | confirmed, does not prove yet | unchanged, `false` |
    /// | `expired` by a provisional fact only | provisional | unchanged, `false` (no re-versioning every tick) |
    /// | `expired` by a confirmed fact or an on-chain `MessageExpired` | any | unchanged, `false` (never a downgrade) |
    /// | source not final | any | unchanged, `false` |
    pub(crate) fn prove_clock_expiry(&mut self, fact: ClockExpiry) -> bool {
        if self.expiry_is_final()
            || (fact.provisional && self.status() == Some(MessageStatus::Expired))
        {
            return false;
        }
        let held = self.clock_expiry.replace(fact);
        if self.status() == Some(MessageStatus::Expired) {
            return true;
        }
        self.clock_expiry = held;
        false
    }

    /// Records the on-chain expiry fact. The first log in content order is
    /// kept; a different log is reported as `DuplicateLeg`.
    pub(crate) fn apply_expiry(&mut self, fact: ExpiryFact) -> LegOutcome {
        apply_fact(&mut self.expired_onchain, fact, |fact| &fact.log)
    }

    /// Records the refund fact; same rule as [`Self::apply_expiry`].
    pub(crate) fn apply_refund(&mut self, fact: RefundFact) -> LegOutcome {
        apply_fact(&mut self.refund, fact, |fact| &fact.log)
    }

    /// Any candidate on either side is not both confirmed and final.
    pub(crate) fn is_unsettled(&self) -> bool {
        fn open(leg: &impl Leg) -> bool {
            leg.state() != OpInteropEventState::Confirmed || !leg.finalized()
        }
        self.sources.iter().any(open) || self.destinations.iter().any(open)
    }
}

/// The messenger's message hash, the identity of a message:
/// `keccak256(abi.encode(destination, source, nonce, sender, target, message))`
/// with Solidity types `(uint256, uint256, uint256, address, address, bytes)`.
///
/// `source` is the chain id of the chain that emitted `SentMessage`; it is not
/// in the event. `RelayedMessage` carries the result as its third topic.
pub(crate) fn message_hash(
    destination: U256,
    source: U256,
    nonce: U256,
    sender: Address,
    target: Address,
    message: &[u8],
) -> B256 {
    keccak256(
        (
            destination,
            source,
            nonce,
            sender,
            target,
            Bytes::copy_from_slice(message),
        )
            .abi_encode_params(),
    )
}

/// The hash `CrossL2Inbox` checks an executing message against:
/// `keccak256(topic0 ‖ topic1 ‖ … ‖ data)` of the initiating log. For a
/// messenger relay this is `ExecutingMessage.msgHash`.
///
/// Not the message hash. Never a key.
pub(crate) fn payload_hash(log: &alloy::primitives::Log) -> B256 {
    let topics = log.data.topics();
    let mut preimage = Vec::with_capacity(topics.len() * 32 + log.data.data.len());
    for topic in topics {
        preimage.extend_from_slice(topic.as_slice());
    }
    preimage.extend_from_slice(&log.data.data);
    keccak256(preimage)
}

/// Buffer key for an OP interop message: the first 8 bytes, big-endian, of
/// `keccak256(message_hash)`. The same derivation the AMB and xDai indexers
/// use for their own identities; each protocol keeps its own copy.
pub(crate) fn key_from_message_hash(message_hash: &B256, bridge_id: i32) -> Result<Key> {
    let digest = keccak256(message_hash);
    let bytes: [u8; 8] = digest.as_slice()[..8].try_into()?;
    Ok(Key::new(
        i64::from_be_bytes(bytes),
        i16::try_from(bridge_id).context("bridge_id out of range")?,
    ))
}

#[cfg(test)]
mod tests {
    use alloy::primitives::{b256, bytes};

    use super::{
        super::{
            abi::v1,
            test_fixtures::{
                DESTINATION_CHAIN_ID, SOURCE_CHAIN_ID, executing_message_log, relayed_message_log,
                sent_message_logs,
            },
        },
        *,
    };

    const MESSAGE_0_HASH: B256 =
        b256!("274fa1e522d77c94a725679b973bd3070ac910488a6a5cf023c1469f94655eaa");
    const MESSAGE_1_HASH: B256 =
        b256!("56d7d57eb31833c6a0c545b97b72a4ddb4b7c4b6efac3252a8f1db21d96c203b");
    const MESSAGE_0_PAYLOAD_HASH: B256 =
        b256!("bb39b9f3ce34b43c1ae2bcc42aa7a2ceb451b20cdd22f2396d2ea6ce16bf31fb");

    fn hash_of_sent_message(log: &alloy::rpc::types::Log) -> B256 {
        let event = log
            .log_decode::<v1::SentMessage>()
            .expect("fixture SentMessage decodes")
            .inner
            .data;
        message_hash(
            event.destination,
            U256::from(SOURCE_CHAIN_ID),
            event.messageNonce,
            event.sender,
            event.target,
            &event.message,
        )
    }

    #[test]
    fn test_message_hash_matches_devnet_vectors() {
        let [first, second] = sent_message_logs();

        assert_eq!(hash_of_sent_message(&first), MESSAGE_0_HASH);
        assert_eq!(hash_of_sent_message(&second), MESSAGE_1_HASH);

        // The relay names the same message: third topic of `RelayedMessage`.
        let relayed = relayed_message_log();
        assert_eq!(relayed.topics()[3], MESSAGE_0_HASH);

        // The vector spelled out, independent of the event decoder.
        assert_eq!(
            message_hash(
                U256::from(DESTINATION_CHAIN_ID),
                U256::from(SOURCE_CHAIN_ID),
                U256::from(1),
                Address::repeat_byte(0x11),
                Address::repeat_byte(0x22),
                &bytes!("deadbeef"),
            ),
            MESSAGE_1_HASH
        );
    }

    #[test]
    fn test_payload_hash_matches_executing_message_msg_hash() {
        let [first, second] = sent_message_logs();

        assert_eq!(payload_hash(&first.inner), MESSAGE_0_PAYLOAD_HASH);
        // `ExecutingMessage.msgHash` is its first indexed parameter.
        assert_eq!(executing_message_log().topics()[1], MESSAGE_0_PAYLOAD_HASH);
        // The two hashes of one message are different things.
        assert_ne!(payload_hash(&first.inner), MESSAGE_0_HASH);
        assert_ne!(payload_hash(&second.inner), payload_hash(&first.inner));
    }

    #[test]
    fn test_key_from_message_hash_vectors() {
        assert_eq!(
            key_from_message_hash(&MESSAGE_0_HASH, 2004).unwrap(),
            Key::new(-8172949633179243438, 2004)
        );
        assert_eq!(
            key_from_message_hash(&MESSAGE_1_HASH, 2004).unwrap(),
            Key::new(-5851365123218774601, 2004)
        );
        assert!(
            key_from_message_hash(&MESSAGE_0_HASH, i32::from(i16::MAX) + 1).is_err(),
            "a bridge id outside the buffer key's range is rejected"
        );
    }

    fn log_ref(chain_id: ChainId, block_byte: u8, log_index: u64) -> LogRef {
        LogRef {
            chain_id,
            block_number: 100 + u64::from(block_byte),
            block_hash: B256::repeat_byte(block_byte),
            block_timestamp: chrono::DateTime::from_timestamp(1_794_670_098, 0)
                .unwrap()
                .naive_utc(),
            transaction_hash: B256::repeat_byte(block_byte.wrapping_add(1)),
            log_index,
        }
    }

    fn source_leg(message_hash: B256, block_byte: u8, log_index: u64) -> SourceLeg {
        SourceLeg {
            log: log_ref(SOURCE_CHAIN_ID, block_byte, log_index),
            destination_chain_id: DESTINATION_CHAIN_ID,
            nonce: U256::from(7),
            sender: Address::repeat_byte(0x11),
            target: Address::repeat_byte(0x22),
            message: bytes!("deadbeef"),
            message_hash,
            payload_hash: B256::repeat_byte(0xEE),
            state: OpInteropEventState::Confirmed,
            expiry_deadline: None,
            finalized: true,
        }
    }

    fn destination_leg(message_hash: B256, block_byte: u8, log_index: u64) -> DestinationLeg {
        DestinationLeg {
            log: log_ref(DESTINATION_CHAIN_ID, block_byte, log_index),
            source_chain_id: SOURCE_CHAIN_ID,
            nonce: U256::from(7),
            message_hash,
            return_data_hash: B256::repeat_byte(0xDD),
            executing: None,
            executing_candidates: vec![ExecutingLeg {
                log: log_ref(
                    DESTINATION_CHAIN_ID,
                    block_byte,
                    log_index.saturating_sub(1),
                ),
                msg_hash: B256::repeat_byte(0xEE),
                origin: Address::repeat_byte(0x23),
                source_chain_id: U256::from(SOURCE_CHAIN_ID),
                source_block_number: U256::from(101),
                source_log_index: U256::from(1),
                source_timestamp: U256::from(1_794_670_098_u64),
            }],
            relay_eth: None,
            state: OpInteropEventState::Confirmed,
            finalized: true,
        }
    }

    /// A payload stored by the previous slice has no `relay_eth` key.
    #[test]
    fn test_message_slice_two_payload_deserializes_without_relay_eth() {
        let hash = format!("0x{}", "ab".repeat(32));
        let raw = format!(
            r#"{{
                "source": null,
                "destination": {{
                    "log": {{
                        "chain_id": 420130020,
                        "block_number": 100,
                        "block_hash": "{hash}",
                        "block_timestamp": "2026-11-16T10:00:00",
                        "transaction_hash": "{hash}",
                        "log_index": 3
                    }},
                    "source_chain_id": 420130019,
                    "nonce": "0x7",
                    "message_hash": "{hash}",
                    "return_data_hash": "{hash}",
                    "executing": null
                }}
            }}"#
        );
        let message: Message = serde_json::from_str(&raw).expect("old payload deserializes");
        let destination = message
            .destinations
            .into_iter()
            .next()
            .expect("destination present");
        assert_eq!(destination.relay_eth, None);
        assert_eq!(destination.source_chain_id, SOURCE_CHAIN_ID);
    }

    /// A payload stored by the previous slice has a populated `executing`
    /// slot and no `executing_candidates` key.
    #[test]
    fn test_message_slice_three_payload_with_executing_deserializes() {
        let hash = format!("0x{}", "ab".repeat(32));
        let raw = format!(
            r#"{{
                "source": null,
                "destination": {{
                    "log": {{
                        "chain_id": 420130020,
                        "block_number": 100,
                        "block_hash": "{hash}",
                        "block_timestamp": "2026-11-16T10:00:00",
                        "transaction_hash": "{hash}",
                        "log_index": 3
                    }},
                    "source_chain_id": 420130019,
                    "nonce": "0x7",
                    "message_hash": "{hash}",
                    "return_data_hash": "{hash}",
                    "executing": {{
                        "log": {{
                            "chain_id": 420130020,
                            "block_number": 100,
                            "block_hash": "{hash}",
                            "block_timestamp": "2026-11-16T10:00:00",
                            "transaction_hash": "{hash}",
                            "log_index": 2
                        }},
                        "msg_hash": "{hash}",
                        "origin": "0x4200000000000000000000000000000000000023",
                        "source_chain_id": "0x1900f163",
                        "source_block_number": "0x65",
                        "source_log_index": "0x1",
                        "source_timestamp": "0x6a0e5e92"
                    }},
                    "relay_eth": null
                }}
            }}"#
        );
        let message: Message = serde_json::from_str(&raw).expect("old payload deserializes");
        let destination = message
            .destinations
            .into_iter()
            .next()
            .expect("destination present");
        assert!(destination.executing_candidates.is_empty());
        let candidates: Vec<_> = destination.candidates().collect();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].source_log_index, U256::from(1));
    }

    #[test]
    fn test_message_relay_eth_round_trips_through_json() {
        let mut destination = destination_leg(MESSAGE_0_HASH, 2, 3);
        let mut second = destination.executing_candidates[0].clone();
        second.log.log_index = 0;
        destination.executing_candidates.push(second);
        destination.relay_eth = Some(RelayEth {
            from: Address::repeat_byte(0x11),
            to: Address::repeat_byte(0x22),
            amount: U256::MAX,
            source: U256::from(SOURCE_CHAIN_ID),
        });
        let mut message = Message::default();
        message.apply_destination(destination.clone());
        let restored: Message =
            serde_json::from_value(serde_json::to_value(&message).unwrap()).unwrap();
        assert_eq!(restored.destinations, vec![destination]);
    }

    #[test]
    fn test_message_round_trips_through_json() {
        let mut message = Message::default();
        message.apply_source(source_leg(MESSAGE_0_HASH, 1, 1));
        message.apply_destination(destination_leg(MESSAGE_0_HASH, 2, 3));

        let json = serde_json::to_value(&message).expect("serializes");
        let restored: Message = serde_json::from_value(json).expect("deserializes");

        assert_eq!(restored.sources, message.sources);
        assert_eq!(restored.destinations, message.destinations);

        // An empty entry and a one-sided one round-trip as well.
        let empty: Message =
            serde_json::from_value(serde_json::to_value(Message::default()).unwrap()).unwrap();
        assert!(empty.sources.is_empty() && empty.destinations.is_empty());

        let mut destination_only = Message::default();
        let mut unpaired = destination_leg(MESSAGE_0_HASH, 2, 3);
        unpaired.executing_candidates.clear();
        destination_only.apply_destination(unpaired.clone());
        let restored: Message =
            serde_json::from_value(serde_json::to_value(&destination_only).unwrap()).unwrap();
        assert!(restored.sources.is_empty());
        assert_eq!(restored.destinations, vec![unpaired]);
    }

    #[test]
    fn test_apply_leg_outcomes() {
        // Source side.
        let mut message = Message::default();
        assert_eq!(
            message.apply_source(source_leg(MESSAGE_0_HASH, 1, 1)),
            LegOutcome::Set
        );
        assert_eq!(
            message.apply_source(source_leg(MESSAGE_0_HASH, 1, 1)),
            LegOutcome::Unchanged,
            "the same log again"
        );
        assert_eq!(
            message.apply_source(source_leg(MESSAGE_0_HASH, 9, 1)),
            LegOutcome::DuplicateLeg,
            "a different confirmed block hash is a different log"
        );
        assert_eq!(
            message.apply_source(source_leg(MESSAGE_0_HASH, 1, 2)),
            LegOutcome::DuplicateLeg,
            "a different confirmed log index is a different log"
        );
        assert_eq!(
            message.apply_source(source_leg(MESSAGE_1_HASH, 1, 1)),
            LegOutcome::KeyCollision
        );
        assert_eq!(
            message.sources,
            vec![
                source_leg(MESSAGE_0_HASH, 1, 1),
                source_leg(MESSAGE_0_HASH, 9, 1),
                source_leg(MESSAGE_0_HASH, 1, 2),
            ],
            "every confirmed log is kept through a duplicate; a collision is dropped"
        );

        // Destination side, on the entry that already holds the source.
        assert_eq!(
            message.apply_destination(destination_leg(MESSAGE_1_HASH, 2, 3)),
            LegOutcome::KeyCollision,
            "a destination for another message must not join this source"
        );
        assert!(message.destinations.is_empty());
        assert_eq!(
            message.apply_destination(destination_leg(MESSAGE_0_HASH, 2, 3)),
            LegOutcome::Set
        );
        assert_eq!(
            message.apply_destination(destination_leg(MESSAGE_0_HASH, 2, 3)),
            LegOutcome::Unchanged
        );
        assert_eq!(
            message.apply_destination(destination_leg(MESSAGE_0_HASH, 8, 3)),
            LegOutcome::DuplicateLeg
        );
        assert_eq!(
            message.destinations,
            vec![
                destination_leg(MESSAGE_0_HASH, 2, 3),
                destination_leg(MESSAGE_0_HASH, 8, 3)
            ]
        );

        // Destination first: the source of another message collides.
        let mut destination_first = Message::default();
        assert_eq!(
            destination_first.apply_destination(destination_leg(MESSAGE_0_HASH, 2, 3)),
            LegOutcome::Set
        );
        assert_eq!(
            destination_first.apply_source(source_leg(MESSAGE_1_HASH, 1, 1)),
            LegOutcome::KeyCollision
        );
        assert!(destination_first.sources.is_empty());
        assert_eq!(
            destination_first.apply_source(source_leg(MESSAGE_0_HASH, 1, 1)),
            LegOutcome::Set
        );
    }

    fn with_state(mut leg: SourceLeg, state: OpInteropEventState) -> SourceLeg {
        leg.state = state;
        leg
    }

    fn log_of(leg: &SourceLeg) -> (B256, u64) {
        (leg.log.block_hash, leg.log.log_index)
    }

    #[test]
    fn test_message_old_payload_shapes_deserialize() {
        let hash = format!("0x{}", "ab".repeat(32));
        let leg = |log_index: u64| {
            format!(
                r#"{{
                    "log": {{
                        "chain_id": 420130019,
                        "block_number": 100,
                        "block_hash": "{hash}",
                        "block_timestamp": "2026-11-16T10:00:00",
                        "transaction_hash": "{hash}",
                        "log_index": {log_index}
                    }},
                    "destination_chain_id": 420130020,
                    "nonce": "0x7",
                    "sender": "0x1111111111111111111111111111111111111111",
                    "target": "0x2222222222222222222222222222222222222222",
                    "message": "0xdeadbeef",
                    "message_hash": "{hash}",
                    "payload_hash": "{hash}"
                }}"#
            )
        };

        // One `source` object, no `state`, and a null `destination`.
        let raw = format!(r#"{{"source": {}, "destination": null}}"#, leg(1));
        let message: Message = serde_json::from_str(&raw).expect("old payload deserializes");
        assert_eq!(message.sources.len(), 1);
        assert_eq!(message.sources[0].state, OpInteropEventState::Confirmed);
        assert!(message.destinations.is_empty());

        // The new list form.
        let raw = format!(
            r#"{{"sources": [{}, {}], "destinations": []}}"#,
            leg(1),
            leg(2)
        );
        let message: Message = serde_json::from_str(&raw).expect("list payload deserializes");
        assert_eq!(message.sources.len(), 2);

        // A missing key is an empty list.
        let message: Message = serde_json::from_str("{}").expect("empty payload deserializes");
        assert!(message.sources.is_empty() && message.destinations.is_empty());

        // Payloads stored before slice 7 have no deadline and no clock fact.
        assert!(message.clock_expiry.is_none());
        let raw = format!(r#"{{"sources": [{}]}}"#, leg(1));
        let message: Message = serde_json::from_str(&raw).expect("pre-expiry payload deserializes");
        assert_eq!(message.sources[0].expiry_deadline, None);
        assert_eq!(message.clock_expiry, None);
    }

    #[test]
    fn test_message_clock_expiry_is_stored_only_when_it_proves_expiry() {
        let time = |secs: i64| {
            chrono::DateTime::from_timestamp(1_700_000_000 + secs, 0)
                .expect("valid timestamp")
                .naive_utc()
        };
        let fact = |secs: i64| ClockExpiry {
            frontier_block: secs as u64,
            frontier_timestamp: time(secs),
            provisional: false,
        };
        let pfact = |secs: i64| ClockExpiry {
            provisional: true,
            ..fact(secs)
        };
        let source = |deadline: i64, state: OpInteropEventState| {
            let mut leg = with_state(source_leg(MESSAGE_0_HASH, 1, 1), state);
            leg.expiry_deadline = Some(time(deadline));
            leg
        };

        // A frontier at the deadline proves nothing: not stored.
        let mut message = Message::default();
        message.apply_source(source(10, OpInteropEventState::Confirmed));
        assert!(!message.prove_clock_expiry(fact(10)));
        assert_eq!(message.clock_expiry, None);
        assert_eq!(message.status(), Some(MessageStatus::Initiated));

        // Past the deadline: stored, and the entry folds to `expired`.
        assert!(message.prove_clock_expiry(fact(11)));
        assert_eq!(message.clock_expiry, Some(fact(11)));
        assert_eq!(message.status(), Some(MessageStatus::Expired));
        // Already proven: a later fact changes nothing.
        assert!(!message.prove_clock_expiry(fact(12)));
        assert_eq!(message.clock_expiry, Some(fact(11)));
        // The fact does not make the entry unsettled and retraction ignores it.
        assert!(!message.is_unsettled());
        assert!(!message.retract(&[]));
        let json = serde_json::to_string(&message).expect("serializes");
        let back: Message = serde_json::from_str(&json).expect("round-trips");
        assert_eq!(back.clock_expiry, Some(fact(11)));

        // A provisional source cannot expire: the fact is not stored.
        let mut message = Message::default();
        message.apply_source(source(10, OpInteropEventState::Provisional));
        assert!(!message.prove_clock_expiry(fact(11)));
        assert_eq!(message.clock_expiry, None);

        // Nor a confirmed source that is not final.
        let mut message = Message::default();
        message.apply_source(not_final(source(10, OpInteropEventState::Confirmed)));
        assert!(!message.prove_clock_expiry(fact(11)));
        assert!(!message.prove_clock_expiry(pfact(11)));
        assert_eq!(message.clock_expiry, None);

        // Neither can an entry holding a relay.
        let mut message = Message::default();
        message.apply_source(source(10, OpInteropEventState::Confirmed));
        message.apply_destination(destination_leg(MESSAGE_0_HASH, 2, 3));
        assert!(!message.prove_clock_expiry(fact(11)));
        assert_eq!(message.clock_expiry, None);

        // A held fact that no longer proves expiry (the source was
        // re-included with a later deadline) is replaced by one that does.
        let mut message = Message::default();
        message.apply_source(source(20, OpInteropEventState::Confirmed));
        message.clock_expiry = Some(fact(11));
        assert_eq!(message.status(), Some(MessageStatus::Initiated));
        assert!(!message.prove_clock_expiry(fact(15)), "15 proves nothing");
        assert_eq!(message.clock_expiry, Some(fact(11)), "kept as it was");
        assert!(message.prove_clock_expiry(fact(21)));
        assert_eq!(message.clock_expiry, Some(fact(21)));
        assert_eq!(message.status(), Some(MessageStatus::Expired));

        // A provisional fact that proves expiry is stored, and is replaced by
        // a later proving provisional one only while the entry is not expired.
        let mut message = Message::default();
        message.apply_source(source(10, OpInteropEventState::Confirmed));
        assert!(!message.prove_clock_expiry(pfact(10)), "proves nothing");
        assert_eq!(message.clock_expiry, None);
        assert!(message.prove_clock_expiry(pfact(11)));
        assert_eq!(message.clock_expiry, Some(pfact(11)));
        assert_eq!(message.status(), Some(MessageStatus::Expired));
        assert!(!message.expiry_is_final());
        // A second provisional fact: unchanged.
        assert!(!message.prove_clock_expiry(pfact(12)));
        assert_eq!(message.clock_expiry, Some(pfact(11)));
        // A confirmed fact that does not prove yet: unchanged.
        assert!(!message.prove_clock_expiry(fact(10)));
        assert_eq!(message.clock_expiry, Some(pfact(11)));
        // A confirmed fact that proves: the upgrade.
        assert!(message.prove_clock_expiry(fact(12)));
        assert_eq!(message.clock_expiry, Some(fact(12)));
        assert!(message.expiry_is_final());
        // A confirmed fact is never replaced, by either kind.
        assert!(!message.prove_clock_expiry(pfact(13)));
        assert!(!message.prove_clock_expiry(fact(13)));
        assert_eq!(message.clock_expiry, Some(fact(12)));

        // A provisional fact replaces a held one that no longer proves.
        let mut message = Message::default();
        message.apply_source(source(20, OpInteropEventState::Confirmed));
        message.clock_expiry = Some(fact(11));
        assert!(message.prove_clock_expiry(pfact(21)));
        assert_eq!(message.clock_expiry, Some(pfact(21)));
    }

    #[test]
    fn test_clock_expiry_payload_without_provisional_is_confirmed() {
        let raw = r#"{"clock_expiry": {"frontier_block": 7, "frontier_timestamp": "2026-11-16T10:00:00"}}"#;
        let message: Message = serde_json::from_str(raw).expect("old-form payload deserializes");
        let fact = message.clock_expiry.expect("fact present");
        assert!(!fact.provisional);
        assert_eq!(fact.frontier_block, 7);

        let provisional = Message {
            clock_expiry: Some(ClockExpiry {
                provisional: true,
                ..fact
            }),
            ..Message::default()
        };
        let json = serde_json::to_string(&provisional).expect("serializes");
        let back: Message = serde_json::from_str(&json).expect("round-trips");
        assert_eq!(back.clock_expiry, provisional.clock_expiry);
        assert!(back.clock_expiry.is_some_and(|fact| fact.provisional));
    }

    #[test]
    fn test_apply_confirmed_wins_over_any_state() {
        let provisional = with_state(
            source_leg(MESSAGE_0_HASH, 1, 1),
            OpInteropEventState::Provisional,
        );
        let confirmed = source_leg(MESSAGE_0_HASH, 1, 1);

        let mut message = Message::default();
        message.apply_source(provisional.clone());
        assert_eq!(
            message.apply_source(confirmed.clone()),
            LegOutcome::Confirmed
        );
        assert_eq!(message.sources[0].state, OpInteropEventState::Confirmed);

        // Confirmed, then provisional: stays confirmed.
        assert_eq!(
            message.apply_source(provisional.clone()),
            LegOutcome::Unchanged
        );
        assert_eq!(message.sources[0].state, OpInteropEventState::Confirmed);

        // Retracted: an overlay read leaves it, a confirmed one revives it.
        let mut message = Message::default();
        message.apply_source(provisional.clone());
        assert!(message.retract(&[log_of(&provisional)]));
        assert_eq!(message.apply_source(provisional), LegOutcome::Unchanged);
        assert_eq!(message.sources[0].state, OpInteropEventState::Retracted);
        assert_eq!(message.apply_source(confirmed), LegOutcome::Confirmed);
        assert_eq!(message.sources[0].state, OpInteropEventState::Confirmed);
        assert_eq!(message.sources.len(), 1);
    }

    #[test]
    fn test_apply_adds_a_candidate_for_another_log() {
        let mut message = Message::default();
        let first = with_state(
            source_leg(MESSAGE_0_HASH, 1, 1),
            OpInteropEventState::Provisional,
        );
        let mut second = with_state(
            source_leg(MESSAGE_0_HASH, 2, 1),
            OpInteropEventState::Provisional,
        );
        second.log.block_number = first.log.block_number;
        assert_eq!(message.apply_source(first), LegOutcome::Set);
        assert_eq!(message.apply_source(second), LegOutcome::Added);
        assert_eq!(message.sources.len(), 2);
    }

    #[test]
    fn test_retract_marks_only_provisional_candidates() {
        let provisional = with_state(
            source_leg(MESSAGE_0_HASH, 1, 1),
            OpInteropEventState::Provisional,
        );
        let confirmed = source_leg(MESSAGE_0_HASH, 2, 1);
        let mut message = Message::default();
        message.apply_source(provisional.clone());
        message.apply_source(confirmed.clone());

        // A log of another message is ignored.
        assert!(!message.retract(&[(B256::repeat_byte(0x77), 1)]));
        assert!(message.retract(&[log_of(&provisional), log_of(&confirmed)]));
        assert!(
            !message.retract(&[log_of(&provisional)]),
            "a repeat changes nothing"
        );
        assert_eq!(message.sources[0].state, OpInteropEventState::Retracted);
        assert_eq!(message.sources[1].state, OpInteropEventState::Confirmed);
    }

    /// `leg` with the final flag cleared.
    fn not_final<L: Leg>(mut leg: L) -> L {
        leg.set_finalized(false);
        leg
    }

    #[test]
    fn test_mark_final_flags_confirmed_legs_at_or_below_their_own_chains_frontier() {
        let frontiers = |source: u64, destination: u64| {
            move |chain_id: ChainId| {
                if chain_id == SOURCE_CHAIN_ID {
                    source
                } else {
                    destination
                }
            }
        };
        // Blocks 101 (source chain) and 102 (destination chain).
        let mut message = Message::default();
        message.apply_source(not_final(source_leg(MESSAGE_0_HASH, 1, 1)));
        message.apply_destination(not_final(destination_leg(MESSAGE_0_HASH, 2, 3)));

        assert!(message.mark_final(frontiers(100, 200)));
        assert!(!message.sources[0].finalized);
        assert!(message.destinations[0].finalized);

        assert!(message.mark_final(frontiers(101, 200)));
        assert!(message.sources[0].finalized);
        assert!(!message.mark_final(frontiers(101, 200)), "nothing new");

        let mut message = Message::default();
        message.apply_source(not_final(with_state(
            source_leg(MESSAGE_0_HASH, 1, 1),
            OpInteropEventState::Provisional,
        )));
        message.apply_destination(not_final(DestinationLeg {
            state: OpInteropEventState::Retracted,
            ..destination_leg(MESSAGE_0_HASH, 2, 3)
        }));
        assert!(!message.mark_final(frontiers(u64::MAX, u64::MAX)));
        assert!(!message.sources[0].finalized);
        assert!(!message.destinations[0].finalized);
    }

    #[test]
    fn test_settle_range_verdicts() {
        use OpInteropEventState::{Confirmed, Provisional, Retracted};

        let canonical_log = log_of(&source_leg(MESSAGE_0_HASH, 1, 1));
        let canonical = HashSet::from([canonical_log]);
        // Blocks 100 + byte; the range is 100..=105 of the source chain.
        let range = FinalRange {
            chain_id: SOURCE_CHAIN_ID,
            from: 100,
            to: 105,
            canonical: &canonical,
        };

        for state in [Provisional, Confirmed, Retracted] {
            let mut message = Message {
                sources: vec![
                    not_final(with_state(source_leg(MESSAGE_0_HASH, 1, 1), state)),
                    not_final(with_state(source_leg(MESSAGE_0_HASH, 2, 1), state)),
                    // Outside the range.
                    not_final(with_state(source_leg(MESSAGE_0_HASH, 9, 1), state)),
                ],
                // The other chain.
                destinations: vec![not_final(DestinationLeg {
                    state,
                    ..destination_leg(MESSAGE_0_HASH, 3, 3)
                })],
                ..Default::default()
            };

            assert!(message.settle_range(&range), "from {state:?}");
            let verdicts: Vec<_> = message
                .sources
                .iter()
                .map(|leg| (leg.state, leg.finalized))
                .collect();
            assert_eq!(
                verdicts,
                vec![(Confirmed, true), (Retracted, false), (state, false)],
                "from {state:?}"
            );
            assert_eq!(message.destinations[0].state, state);
            assert!(!message.destinations[0].finalized);
            assert!(!message.settle_range(&range), "nothing left to change");
        }
    }

    #[test]
    fn test_apply_leg_keeps_the_final_flag() {
        let mut message = Message::default();
        message.apply_source(source_leg(MESSAGE_0_HASH, 1, 1));

        for state in [
            OpInteropEventState::Confirmed,
            OpInteropEventState::Provisional,
        ] {
            let outcome = message.apply_source(not_final(with_state(
                source_leg(MESSAGE_0_HASH, 1, 1),
                state,
            )));
            assert_eq!(outcome, LegOutcome::Unchanged);
            assert!(message.sources[0].finalized, "replayed as {state:?}");
        }
    }

    #[test]
    fn test_is_unsettled() {
        let mut message = Message::default();
        assert!(
            !message.is_unsettled(),
            "an empty entry holds nothing unsettled"
        );
        message.apply_source(source_leg(MESSAGE_0_HASH, 1, 1));
        message.apply_destination(destination_leg(MESSAGE_0_HASH, 2, 3));
        assert!(!message.is_unsettled());

        let mut open = Message::default();
        open.apply_source(not_final(source_leg(MESSAGE_0_HASH, 1, 1)));
        assert!(open.is_unsettled(), "a confirmed, non-final leg");

        message.apply_destination(DestinationLeg {
            state: OpInteropEventState::Provisional,
            ..destination_leg(MESSAGE_0_HASH, 5, 3)
        });
        assert!(message.is_unsettled());

        let mut retracted = Message::default();
        let leg = with_state(
            source_leg(MESSAGE_0_HASH, 1, 1),
            OpInteropEventState::Provisional,
        );
        retracted.apply_source(leg.clone());
        retracted.retract(&[log_of(&leg)]);
        assert!(
            retracted.is_unsettled(),
            "a retracted candidate is not confirmed"
        );
    }

    fn expiry_fact(block_byte: u8, log_index: u64) -> ExpiryFact {
        ExpiryFact {
            log: log_ref(SOURCE_CHAIN_ID, block_byte, log_index),
            message_hash: MESSAGE_0_HASH,
            undelivered_at: U256::from(1_795_000_000_u64),
        }
    }

    fn refund_fact(block_byte: u8, log_index: u64) -> RefundFact {
        RefundFact {
            log: log_ref(SOURCE_CHAIN_ID, block_byte, log_index),
            message_hash: MESSAGE_0_HASH,
            from: Address::repeat_byte(0x11),
            amount: U256::from(5),
        }
    }

    #[test]
    fn test_apply_expiry_and_refund_keep_the_first_log_in_content_order() {
        let mut message = Message::default();
        assert_eq!(message.apply_expiry(expiry_fact(5, 3)), LegOutcome::Set);
        assert_eq!(message.apply_refund(refund_fact(5, 4)), LegOutcome::Set);

        // The same log again.
        assert_eq!(
            message.apply_expiry(expiry_fact(5, 3)),
            LegOutcome::Unchanged
        );
        assert_eq!(
            message.apply_refund(refund_fact(5, 4)),
            LegOutcome::Unchanged
        );

        // A different log that is later in content order: reported, not kept.
        assert_eq!(
            message.apply_expiry(expiry_fact(5, 9)),
            LegOutcome::DuplicateLeg
        );
        assert_eq!(message.expired_onchain.as_ref().unwrap().log.log_index, 3);
        assert_eq!(
            message.apply_expiry(expiry_fact(9, 1)),
            LegOutcome::DuplicateLeg
        );
        assert_eq!(message.expired_onchain.as_ref().unwrap().log.log_index, 3);

        // An earlier one wins: lowest block number, then log index, then hash.
        assert_eq!(
            message.apply_expiry(expiry_fact(4, 50)),
            LegOutcome::DuplicateLeg
        );
        assert_eq!(
            message.expired_onchain.as_ref().unwrap().log.block_number,
            104
        );
        assert_eq!(
            message.apply_expiry(expiry_fact(4, 7)),
            LegOutcome::DuplicateLeg
        );
        assert_eq!(message.expired_onchain.as_ref().unwrap().log.log_index, 7);
        let mut other_hash = expiry_fact(4, 7);
        other_hash.log.block_hash = B256::repeat_byte(1);
        assert_eq!(message.apply_expiry(other_hash), LegOutcome::DuplicateLeg);
        assert_eq!(
            message.expired_onchain.as_ref().unwrap().log.block_hash,
            B256::repeat_byte(1)
        );

        assert_eq!(
            message.apply_refund(refund_fact(3, 0)),
            LegOutcome::DuplicateLeg
        );
        assert_eq!(message.refund.as_ref().unwrap().log.block_number, 103);

        // Facts neither make an entry unsettled nor get retracted.
        assert!(!message.is_unsettled());
        assert!(!message.retract(&[(B256::repeat_byte(1), 7)]));
        assert!(message.expired_onchain.is_some());
    }

    /// A payload stored before slice 7b has neither fact.
    #[test]
    fn test_message_payload_without_facts_deserializes() {
        let message: Message =
            serde_json::from_str(r#"{"sources": [], "destinations": []}"#).expect("old payload");
        assert!(message.expired_onchain.is_none());
        assert!(message.refund.is_none());

        let mut with_facts = Message::default();
        with_facts.apply_expiry(expiry_fact(5, 3));
        with_facts.apply_refund(refund_fact(5, 4));
        let round_tripped: Message =
            serde_json::from_value(serde_json::to_value(&with_facts).unwrap()).unwrap();
        assert_eq!(round_tripped.expired_onchain, with_facts.expired_onchain);
        assert_eq!(round_tripped.refund, with_facts.refund);
    }
}
