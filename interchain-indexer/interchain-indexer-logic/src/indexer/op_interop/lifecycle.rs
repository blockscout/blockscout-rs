// SPDX-License-Identifier: LicenseRef-Blockscout

//! The status fold of an OP interop message (ADR-022): a pure function of the
//! `SentMessage` and `RelayedMessage` observations, buffer legs or ledger rows
//! alike, so the stored status can be checked against the ledger.

use std::cmp::Reverse;

use alloy::primitives::B256;
use chrono::NaiveDateTime;
use interchain_indexer_entity::sea_orm_active_enums::MessageStatus;

use super::types::{DestinationLeg, SourceLeg};
use crate::protocol_metadata::OpInteropEventState;

/// One `SentMessage` or `RelayedMessage` observation: a buffer leg or a ledger
/// row. Executing rows are not folded: they share their relay's block, so
/// their state is the relay's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LegView {
    pub(super) state: OpInteropEventState,
    pub(super) block_number: u64,
    pub(super) block_hash: B256,
    pub(super) log_index: u64,
    /// The relay deadline of a source; `None` for a relay and for a source
    /// stored before slice 7. It does not enter `order_key`.
    pub(super) expiry_deadline: Option<NaiveDateTime>,
    /// The leg's block is final (ADR-025). It does not enter `order_key`.
    pub(super) finalized: bool,
}

impl LegView {
    pub(super) fn of_source(leg: &SourceLeg) -> Self {
        Self {
            state: leg.state,
            block_number: leg.log.block_number,
            block_hash: leg.log.block_hash,
            log_index: leg.log.log_index,
            expiry_deadline: leg.expiry_deadline,
            finalized: leg.finalized,
        }
    }

    pub(super) fn of_destination(leg: &DestinationLeg) -> Self {
        Self {
            state: leg.state,
            block_number: leg.log.block_number,
            block_hash: leg.log.block_hash,
            log_index: leg.log.log_index,
            expiry_deadline: None,
            finalized: leg.finalized,
        }
    }

    /// Test oracle: the view of a ledger row; `None` for an unknown state or a
    /// value that does not fit. The ledger does not store finality; the oracle
    /// assumes every confirmed row is final, which holds for the test
    /// `run_context`.
    #[cfg(test)]
    pub(super) fn of_ledger(
        row: &interchain_indexer_entity::op_interop_events::Model,
    ) -> Option<Self> {
        Some(Self {
            state: OpInteropEventState::parse(&row.state)?,
            block_number: u64::try_from(row.block_number).ok()?,
            block_hash: B256::try_from(row.block_hash.as_slice()).ok()?,
            log_index: u64::try_from(row.log_index).ok()?,
            expiry_deadline: None,
            finalized: true,
        })
    }

    /// Confirmed before provisional, then the highest block, then the lowest log
    /// index, then the lowest block hash.
    fn order_key(&self) -> (bool, Reverse<u64>, u64, B256) {
        (
            self.state != OpInteropEventState::Confirmed,
            Reverse(self.block_number),
            self.log_index,
            self.block_hash,
        )
    }
}

fn best(legs: &[LegView], keep: impl Fn(&LegView) -> bool) -> Option<usize> {
    legs.iter()
        .enumerate()
        .filter(|(_, leg)| keep(leg))
        .min_by_key(|(_, leg)| leg.order_key())
        .map(|(index, _)| index)
}

/// The candidate a side stands for: confirmed before provisional, then the
/// highest block, then the lowest log index, then the lowest block hash.
/// Never a retracted one. Content order, not arrival order, so the same fold
/// runs over ledger rows.
pub(super) fn active(legs: &[LegView]) -> Option<usize> {
    best(legs, |leg| leg.state != OpInteropEventState::Retracted)
}

/// What the row and `extra` show: the active candidate, else the retracted one
/// with the highest block (same tie-breaks).
pub(super) fn shown(legs: &[LegView]) -> Option<usize> {
    active(legs).or_else(|| best(legs, |_| true))
}

/// The evidence of expiry an entry (or a message's ledger rows) holds
/// (ADR-023). Either proves it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ExpiryEvidence {
    /// The timestamp of the destination's confirmed frontier block, present
    /// only once the expiry job has put its fact into the entry.
    pub(super) clock_frontier: Option<NaiveDateTime>,
    /// A confirmed on-chain `MessageExpired` of the message.
    pub(super) onchain: bool,
}

/// The message status the candidates imply; `None` means no canonical row.
///
/// Expiry is proven by `evidence`: a confirmed **and final** active source
/// whose deadline is strictly before the clock frontier (a relay at exactly the
/// deadline is still valid), or a confirmed and final active source with an
/// on-chain `MessageExpired` (ADR-025: a message cannot expire before its send
/// is final). Either needs no active relay: an active relay still wins.
pub(super) fn status(
    sources: &[LegView],
    relays: &[LegView],
    evidence: ExpiryEvidence,
) -> Option<MessageStatus> {
    if sources.is_empty() {
        return None;
    }
    let Some(source) = active(sources).map(|index| sources[index]) else {
        return Some(MessageStatus::Invalidated);
    };
    let Some(relay) = active(relays).map(|index| relays[index]) else {
        let expired = source.state == OpInteropEventState::Confirmed
            && source.finalized
            && (evidence.onchain
                || evidence.clock_frontier.is_some_and(|frontier| {
                    source
                        .expiry_deadline
                        .is_some_and(|deadline| deadline < frontier)
                }));
        return Some(if expired {
            MessageStatus::Expired
        } else {
            MessageStatus::Initiated
        });
    };
    Some(
        if source.state == OpInteropEventState::Confirmed
            && relay.state == OpInteropEventState::Confirmed
        {
            MessageStatus::Completed
        } else {
            MessageStatus::PendingFinality
        },
    )
}

/// Every active candidate is confirmed and final: a reorg can take back nothing
/// the row shows (ADR-025). `false` without an active source.
pub(super) fn settled(sources: &[LegView], relays: &[LegView]) -> bool {
    let is_final = |leg: &LegView| leg.state == OpInteropEventState::Confirmed && leg.finalized;
    active(sources).is_some_and(|index| is_final(&sources[index]))
        && active(relays).is_none_or(|index| is_final(&relays[index]))
}

/// Test oracle: `status` over the `sent_message` / `relayed_message` rows of
/// one message; `onchain` is a confirmed `message_expired` row.
#[cfg(test)]
pub(super) fn status_of_ledger(
    rows: &[interchain_indexer_entity::op_interop_events::Model],
) -> Option<MessageStatus> {
    let views = |kind: &str| -> Vec<LegView> {
        rows.iter()
            .filter(|row| row.event_kind == kind)
            .filter_map(LegView::of_ledger)
            .collect()
    };
    // Facts enter the entry from final blocks only: a provisional
    // `message_expired` row proves nothing yet.
    let onchain = views("message_expired")
        .iter()
        .any(|view| view.state == OpInteropEventState::Confirmed);
    status(
        &views("sent_message"),
        &views("relayed_message"),
        ExpiryEvidence {
            clock_frontier: None,
            onchain,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(state: OpInteropEventState, block_number: u64, log_index: u64, hash: u8) -> LegView {
        LegView {
            state,
            block_number,
            block_hash: B256::repeat_byte(hash),
            log_index,
            expiry_deadline: None,
            finalized: true,
        }
    }

    fn at(secs: i64) -> NaiveDateTime {
        chrono::DateTime::from_timestamp(secs, 0)
            .expect("valid timestamp")
            .naive_utc()
    }

    fn with_deadline(state: OpInteropEventState, deadline: i64) -> LegView {
        LegView {
            expiry_deadline: Some(at(deadline)),
            ..view(state, 10, 1, 1)
        }
    }

    /// `status` with no clock fact.
    fn fold(sources: &[LegView], relays: &[LegView]) -> Option<MessageStatus> {
        status(sources, relays, ExpiryEvidence::default())
    }

    fn clock(frontier: i64) -> ExpiryEvidence {
        ExpiryEvidence {
            clock_frontier: Some(at(frontier)),
            onchain: false,
        }
    }

    const ONCHAIN: ExpiryEvidence = ExpiryEvidence {
        clock_frontier: None,
        onchain: true,
    };

    const P: OpInteropEventState = OpInteropEventState::Provisional;
    const C: OpInteropEventState = OpInteropEventState::Confirmed;
    const R: OpInteropEventState = OpInteropEventState::Retracted;

    #[test]
    fn test_status_table() {
        let s = |state| vec![view(state, 10, 1, 1)];
        // No source: no row, whatever the relays say.
        assert_eq!(fold(&[], &[]), None);
        assert_eq!(fold(&[], &s(C)), None);
        // Every source retracted.
        assert_eq!(fold(&s(R), &[]), Some(MessageStatus::Invalidated));
        assert_eq!(fold(&s(R), &s(C)), Some(MessageStatus::Invalidated));
        // An active source, no active relay.
        assert_eq!(fold(&s(P), &[]), Some(MessageStatus::Initiated));
        assert_eq!(fold(&s(C), &s(R)), Some(MessageStatus::Initiated));
        // Both confirmed.
        assert_eq!(fold(&s(C), &s(C)), Some(MessageStatus::Completed));
        // Relayed, an active leg not confirmed.
        assert_eq!(fold(&s(P), &s(C)), Some(MessageStatus::PendingFinality));
        assert_eq!(fold(&s(C), &s(P)), Some(MessageStatus::PendingFinality));
        assert_eq!(fold(&s(P), &s(P)), Some(MessageStatus::PendingFinality));
        // A confirmed relay beats a provisional one at the same side.
        assert_eq!(
            fold(&s(C), &[view(P, 20, 3, 2), view(C, 10, 3, 3)]),
            Some(MessageStatus::Completed)
        );
        // A retracted source beside a live one.
        assert_eq!(
            fold(&[view(R, 5, 1, 1), view(C, 9, 1, 2)], &[]),
            Some(MessageStatus::Initiated)
        );
    }

    #[test]
    fn test_status_table_clock_expiry() {
        let deadline = 1_000;
        let source = |state| [with_deadline(state, deadline)];
        let expired = |state, frontier: i64| status(&source(state), &[], clock(frontier));

        // The frontier strictly after the deadline expires a confirmed source.
        assert_eq!(expired(C, deadline + 1), Some(MessageStatus::Expired));
        // At exactly the deadline a relay is still valid: not expired.
        assert_eq!(expired(C, deadline), Some(MessageStatus::Initiated));
        // Before the deadline.
        assert_eq!(expired(C, deadline - 1), Some(MessageStatus::Initiated));
        // A provisional source is never expired.
        assert_eq!(expired(P, deadline + 1), Some(MessageStatus::Initiated));
        // Nor a confirmed one that is not final.
        let open = |state| LegView {
            finalized: false,
            ..with_deadline(state, deadline)
        };
        assert_eq!(
            status(&[open(C)], &[], clock(deadline + 1)),
            Some(MessageStatus::Initiated)
        );
        // `completed` does not need finality.
        let open_relay = LegView {
            finalized: false,
            ..view(C, 20, 1, 2)
        };
        assert_eq!(
            status(&[open(C)], &[open_relay], ExpiryEvidence::default()),
            Some(MessageStatus::Completed)
        );
        // No clock fact: the deadline alone changes nothing.
        assert_eq!(
            status(&source(C), &[], ExpiryEvidence::default()),
            Some(MessageStatus::Initiated)
        );
        // A source with no deadline (stored before slice 7) never expires.
        assert_eq!(
            status(&[view(C, 10, 1, 1)], &[], clock(deadline + 1)),
            Some(MessageStatus::Initiated)
        );
        // An active relay wins over the clock, confirmed or not.
        let relay = |state| [view(state, 20, 1, 2)];
        assert_eq!(
            status(&source(C), &relay(C), clock(deadline + 1)),
            Some(MessageStatus::Completed)
        );
        assert_eq!(
            status(&source(C), &relay(P), clock(deadline + 1)),
            Some(MessageStatus::PendingFinality)
        );
        // A retracted relay is not active: the message expires.
        assert_eq!(
            status(&source(C), &relay(R), clock(deadline + 1)),
            Some(MessageStatus::Expired)
        );
        // No source, or every source retracted: the clock changes nothing.
        assert_eq!(status(&[], &[], clock(deadline + 1)), None);
        assert_eq!(
            status(&source(R), &[], clock(deadline + 1)),
            Some(MessageStatus::Invalidated)
        );
    }

    #[test]
    fn test_status_table_onchain_expiry() {
        let source = |state| [with_deadline(state, 1_000)];
        // No deadline and no clock fact needed: the on-chain event proves it.
        assert_eq!(
            status(&[view(C, 10, 1, 1)], &[], ONCHAIN),
            Some(MessageStatus::Expired)
        );
        assert_eq!(
            status(&source(C), &[], ONCHAIN),
            Some(MessageStatus::Expired)
        );
        // The source must be active, confirmed and final.
        let open = LegView {
            finalized: false,
            ..view(C, 10, 1, 1)
        };
        assert_eq!(
            status(&[open], &[], ONCHAIN),
            Some(MessageStatus::Initiated)
        );
        assert_eq!(
            status(&source(P), &[], ONCHAIN),
            Some(MessageStatus::Initiated)
        );
        assert_eq!(
            status(&source(R), &[], ONCHAIN),
            Some(MessageStatus::Invalidated)
        );
        // No source: no row. An active relay still wins.
        assert_eq!(status(&[], &[], ONCHAIN), None);
        assert_eq!(
            status(&source(C), &[view(C, 20, 1, 2)], ONCHAIN),
            Some(MessageStatus::Completed)
        );
        assert_eq!(
            status(&source(C), &[view(P, 20, 1, 2)], ONCHAIN),
            Some(MessageStatus::PendingFinality)
        );
        // A retracted relay is not active.
        assert_eq!(
            status(&source(C), &[view(R, 20, 1, 2)], ONCHAIN),
            Some(MessageStatus::Expired)
        );
        // Both proofs together.
        let both = ExpiryEvidence {
            clock_frontier: Some(at(2_000)),
            onchain: true,
        };
        assert_eq!(status(&source(C), &[], both), Some(MessageStatus::Expired));
    }

    #[test]
    fn test_settled_needs_every_active_leg_final() {
        let s = |state| vec![view(state, 10, 1, 1)];
        let open = |state| {
            vec![LegView {
                finalized: false,
                ..view(state, 10, 1, 1)
            }]
        };
        for (sources, relays, expected) in [
            (vec![], s(C), false),
            (s(R), vec![], false),
            (s(P), vec![], false),
            (open(C), vec![], false),
            (s(C), vec![], true),
            (s(C), s(R), true),
            (s(C), s(P), false),
            (s(C), open(C), false),
            (open(C), s(C), false),
            (s(C), s(C), true),
        ] {
            assert_eq!(
                settled(&sources, &relays),
                expected,
                "{sources:?} {relays:?}"
            );
        }
    }

    #[test]
    fn test_active_and_shown_order() {
        // Confirmed beats provisional at a lower block.
        let legs = [view(P, 20, 1, 1), view(C, 10, 1, 2)];
        assert_eq!(active(&legs), Some(1));
        // Among provisional, the highest block wins.
        let legs = [view(P, 10, 1, 1), view(P, 20, 1, 2)];
        assert_eq!(active(&legs), Some(1));
        // At one height: the lowest log index, then the lowest block hash.
        let legs = [view(P, 10, 5, 1), view(P, 10, 2, 9)];
        assert_eq!(active(&legs), Some(1));
        let legs = [view(P, 10, 2, 9), view(P, 10, 2, 3)];
        assert_eq!(active(&legs), Some(1));
        // `shown` falls back to the highest retracted; `active` never returns it.
        let legs = [view(R, 10, 1, 1), view(R, 30, 1, 2), view(R, 20, 1, 3)];
        assert_eq!(active(&legs), None);
        assert_eq!(shown(&legs), Some(1));
        // `shown` prefers an active candidate over a higher retracted one.
        let legs = [view(R, 30, 1, 1), view(P, 10, 1, 2)];
        assert_eq!(shown(&legs), Some(1));
        assert_eq!(active(&[]), None);
        assert_eq!(shown(&[]), None);
    }

    #[test]
    fn test_order_is_content_not_arrival() {
        // The winner is first, so "the last non-retracted" would fail.
        assert_eq!(active(&[view(C, 10, 1, 1), view(P, 20, 1, 2)]), Some(0));
        assert_eq!(active(&[view(P, 20, 1, 1), view(P, 10, 1, 2)]), Some(0));
        // One block and hash: the lower log index.
        assert_eq!(active(&[view(P, 10, 2, 1), view(P, 10, 9, 1)]), Some(0));
        // One height and log index: the lower block hash.
        assert_eq!(active(&[view(P, 10, 2, 3), view(P, 10, 2, 9)]), Some(0));
        // The fold over a reversed-arrival relay list.
        assert_eq!(
            fold(&[view(C, 5, 1, 1)], &[view(C, 10, 3, 2), view(P, 20, 3, 3)]),
            Some(MessageStatus::Completed)
        );
    }
}
