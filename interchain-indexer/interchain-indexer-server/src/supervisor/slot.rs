// SPDX-License-Identifier: LicenseRef-Blockscout

//! The state of one bridge inside the supervisor.

use std::{
    collections::HashMap,
    fmt::{Display, Formatter},
    sync::{Arc, Mutex, MutexGuard},
};

use chrono::{DateTime, NaiveDateTime, Utc};
use interchain_indexer_entity::sea_orm_active_enums::BridgeType;
use interchain_indexer_logic::CrosschainIndexer;
use serde_json::Value;
use tokio::sync::OwnedMutexGuard;

use super::instance_db::InstanceDb;
use crate::BridgeConfig;

/// Who may exist for this bridge. An instance is built only from `Empty`, and
/// after a completed fence of every session of the bridge.
pub(super) enum Occupant {
    Empty,
    Live {
        indexer: Arc<dyn CrosschainIndexer>,
        db: InstanceDb,
    },
    /// The tasks are gone, the fence did not complete: sessions may still be
    /// open.
    Unfenced(InstanceDb),
}

/// What status shows. It never decides whether a start is allowed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BridgePhase {
    Running,
    Stopping,
    Stopped,
    /// A wipe is in progress. Only ever shown: the slot keeps the phase of
    /// the step it is at.
    Wiping,
    Failed(String),
}

impl Display for BridgePhase {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Running => f.write_str("running"),
            Self::Stopping => f.write_str("stopping"),
            Self::Stopped => f.write_str("stopped"),
            Self::Wiping => f.write_str("wiping"),
            Self::Failed(reason) => write!(f, "failed: {reason}"),
        }
    }
}

/// The step a bridge wipe is at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WipePhase {
    Stopping,
    Deleting,
    Starting,
    Done,
    Failed,
}

impl Display for WipePhase {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Stopping => "stopping",
            Self::Deleting => "deleting",
            Self::Starting => "starting",
            Self::Done => "done",
            Self::Failed => "failed",
        })
    }
}

/// The last wipe of a bridge since the process started.
#[derive(Clone, Debug)]
pub(crate) struct WipeRecord {
    pub operation_id: String,
    pub phase: WipePhase,
    pub actor: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    /// Set once the delete is committed.
    pub audit_id: Option<i64>,
    /// A summary without the causes: those are in the log.
    pub error: Option<String>,
}

/// What status needs to know about an instance once it is gone.
#[derive(Clone, Default)]
pub(super) struct IndexerInfo {
    pub name: String,
    pub description: String,
    pub init_timestamp: Option<NaiveDateTime>,
    pub extra_info: HashMap<String, Value>,
}

impl IndexerInfo {
    pub fn of(indexer: &dyn CrosschainIndexer) -> Self {
        let status = indexer.get_status();
        Self {
            name: indexer.name(),
            description: indexer.description(),
            init_timestamp: Some(status.init_timestamp),
            extra_info: status.extra_info,
        }
    }
}

pub(super) struct SlotState {
    pub occupant: Occupant,
    pub phase: BridgePhase,
    pub operator_stopped: bool,
    pub phase_since: DateTime<Utc>,
    pub info: IndexerInfo,
    pub last_wipe: Option<WipeRecord>,
}

impl SlotState {
    pub fn set_phase(&mut self, phase: BridgePhase) {
        if self.phase != phase {
            self.phase = phase;
            self.phase_since = Utc::now();
        }
    }
}

pub(crate) struct BridgeSlot {
    pub(super) bridge: BridgeConfig,
    /// Serializes the operations on this bridge.
    pub(super) op_lock: Arc<tokio::sync::Mutex<()>>,
    /// Never held across an `.await`.
    state: Mutex<SlotState>,
}

impl BridgeSlot {
    pub(super) fn new(bridge: BridgeConfig) -> Self {
        Self {
            bridge,
            op_lock: Default::default(),
            state: Mutex::new(SlotState {
                occupant: Occupant::Empty,
                phase: BridgePhase::Stopped,
                operator_stopped: false,
                phase_since: Utc::now(),
                info: Default::default(),
                last_wipe: None,
            }),
        }
    }

    pub(super) fn state(&self) -> MutexGuard<'_, SlotState> {
        self.state.lock().expect("bridge slot lock poisoned")
    }
}

/// Holding it proves that the caller has the bridge's operation lock.
pub(crate) struct BridgeGuard {
    pub(super) slot: Arc<BridgeSlot>,
    /// Shared with the task that runs the operation.
    lock: Arc<OwnedMutexGuard<()>>,
}

impl BridgeGuard {
    pub(super) fn new(slot: Arc<BridgeSlot>, lock: OwnedMutexGuard<()>) -> Self {
        Self {
            slot,
            lock: Arc::new(lock),
        }
    }

    pub(super) fn lock(&self) -> Arc<OwnedMutexGuard<()>> {
        self.lock.clone()
    }

    pub(crate) fn bridge_id(&self) -> i32 {
        self.slot.bridge.bridge_id
    }

    pub(crate) fn phase(&self) -> BridgePhase {
        self.slot.state().phase.clone()
    }

    pub(crate) fn operator_stopped(&self) -> bool {
        self.slot.state().operator_stopped
    }

    /// Records that a wipe of the bridge began.
    pub(crate) fn begin_wipe(&self, operation_id: String, actor: String) {
        self.slot.state().last_wipe = Some(WipeRecord {
            operation_id,
            phase: WipePhase::Stopping,
            actor,
            started_at: Utc::now(),
            finished_at: None,
            audit_id: None,
            error: None,
        });
    }

    /// Updates the record of the wipe that [`Self::begin_wipe`] started.
    /// `Done` and `Failed` end it.
    pub(crate) fn update_wipe(&self, update: impl FnOnce(&mut WipeRecord)) {
        if let Some(record) = self.slot.state().last_wipe.as_mut() {
            update(record);
            if matches!(record.phase, WipePhase::Done | WipePhase::Failed) {
                record.finished_at.get_or_insert_with(Utc::now);
            }
        }
    }

    /// Whether a wipe is recorded as in progress.
    pub(crate) fn wipe_unfinished(&self) -> bool {
        let state = self.slot.state();
        state
            .last_wipe
            .as_ref()
            .is_some_and(|record| record.finished_at.is_none())
    }
}

/// One bridge, as status reports it.
pub(crate) struct BridgeSnapshot {
    pub bridge_id: i32,
    pub bridge_name: String,
    pub bridge_type: BridgeType,
    pub name: String,
    pub description: String,
    pub init_timestamp: Option<NaiveDateTime>,
    pub extra_info: HashMap<String, Value>,
    pub phase: BridgePhase,
    pub operator_stopped: bool,
    pub phase_since: DateTime<Utc>,
    pub last_wipe: Option<WipeRecord>,
}

impl BridgeSlot {
    pub(super) fn snapshot(&self) -> BridgeSnapshot {
        let state = self.state();
        let info = match &state.occupant {
            Occupant::Live { indexer, .. } => IndexerInfo::of(indexer.as_ref()),
            Occupant::Empty | Occupant::Unfenced(_) => state.info.clone(),
        };
        // A wipe goes through several phases of the slot; it shows as one.
        let (phase, phase_since) = match &state.last_wipe {
            Some(wipe) if wipe.finished_at.is_none() => (BridgePhase::Wiping, wipe.started_at),
            _ => (state.phase.clone(), state.phase_since),
        };
        BridgeSnapshot {
            bridge_id: self.bridge.bridge_id,
            bridge_name: self.bridge.name.clone(),
            bridge_type: self.bridge.bridge_type.clone(),
            name: info.name,
            description: info.description,
            init_timestamp: info.init_timestamp,
            extra_info: info.extra_info,
            phase,
            operator_stopped: state.operator_stopped,
            phase_since,
            last_wipe: state.last_wipe.clone(),
        }
    }
}
