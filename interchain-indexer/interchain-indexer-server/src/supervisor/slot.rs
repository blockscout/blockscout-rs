// SPDX-License-Identifier: LicenseRef-Blockscout

//! The state of one bridge inside the supervisor.

use std::{
    collections::HashMap,
    fmt::{Display, Formatter},
    sync::{Arc, Mutex, MutexGuard},
};

use chrono::{DateTime, NaiveDateTime, Utc};
use interchain_indexer_logic::CrosschainIndexer;
use serde_json::Value;
use tokio::sync::OwnedMutexGuard;

use super::instance_db::InstanceDb;
use crate::BridgeConfig;

/// Who may exist for this bridge. An instance is built only from `Empty`, and
/// `Empty` is reached only through a completed fence.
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
    Failed(String),
}

impl Display for BridgePhase {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Running => f.write_str("running"),
            Self::Stopping => f.write_str("stopping"),
            Self::Stopped => f.write_str("stopped"),
            Self::Failed(reason) => write!(f, "failed: {reason}"),
        }
    }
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
}

/// One bridge, as status reports it.
pub(crate) struct BridgeSnapshot {
    pub bridge_id: i32,
    pub bridge_name: String,
    pub name: String,
    pub description: String,
    pub init_timestamp: Option<NaiveDateTime>,
    pub extra_info: HashMap<String, Value>,
    pub phase: BridgePhase,
    pub operator_stopped: bool,
    pub phase_since: DateTime<Utc>,
}
