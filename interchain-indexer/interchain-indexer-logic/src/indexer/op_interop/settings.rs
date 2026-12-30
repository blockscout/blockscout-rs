// SPDX-License-Identifier: LicenseRef-Blockscout

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_with::serde_as;

use crate::indexer::failure_ledger::settings::FailureRetrySettings;

#[serde_as]
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct OpInteropIndexerSettings {
    #[serde(default = "default_pull_interval")]
    #[serde_as(as = "serde_with::DurationMilliSeconds<u64>")]
    pub pull_interval_ms: Duration,
    #[serde(default = "default_batch_size")]
    pub batch_size: u64,
    #[serde(default)]
    pub failure_retry: FailureRetrySettings,
    /// Notice a replaced block above `safe`, usually within seconds, read the
    /// replaced heights again and correct their messages. When `false`, they are
    /// corrected only when `safe` passes them.
    #[serde(default = "default_detect_unsafe_reorgs")]
    pub detect_unsafe_reorgs: bool,
    /// The relay deadline after a send: the protocol's `EXPIRY_WINDOW`. A
    /// message with no valid relay by `send block time + window` is `expired`.
    /// Read at ingestion: a change applies to messages read afterwards.
    #[serde(default = "default_expiry_window")]
    #[serde_as(as = "serde_with::DurationSeconds<u64>")]
    pub expiry_window_secs: Duration,
    /// The expiry job's slow cadence. The job ticks every `pull_interval_ms`.
    /// This interval is:
    /// - the longest it reuses the destination's confirmed-frontier block
    ///   time while it needs it;
    /// - its backoff after a failed step;
    /// - how far, in chain time, it pushes back a message that cannot expire
    ///   yet for a reason other than the clock.
    ///
    /// A closed catch-up gate is re-checked after 5 ticks.
    #[serde(default = "default_expiry_check_interval")]
    #[serde_as(as = "serde_with::DurationSeconds<u64>")]
    pub expiry_check_interval_secs: Duration,
}

impl Default for OpInteropIndexerSettings {
    fn default() -> Self {
        Self {
            pull_interval_ms: default_pull_interval(),
            batch_size: default_batch_size(),
            failure_retry: FailureRetrySettings::default(),
            detect_unsafe_reorgs: default_detect_unsafe_reorgs(),
            expiry_window_secs: default_expiry_window(),
            expiry_check_interval_secs: default_expiry_check_interval(),
        }
    }
}

/// One head request plus one log request per interval keeps a chain near one
/// call per second in steady state (the block time is 2 s).
fn default_pull_interval() -> Duration {
    Duration::from_millis(1000)
}

/// Clear of the 1000-block `eth_getLogs` cap seen on OP Stack RPCs.
fn default_batch_size() -> u64 {
    500
}

fn default_detect_unsafe_reorgs() -> bool {
    true
}

/// The protocol's `EXPIRY_WINDOW`: seven days.
fn default_expiry_window() -> Duration {
    Duration::from_secs(604_800)
}

fn default_expiry_check_interval() -> Duration {
    Duration::from_secs(60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_op_interop_settings_defaults() {
        let settings: OpInteropIndexerSettings =
            serde_json::from_value(serde_json::json!({})).expect("empty settings deserialize");

        assert_eq!(settings, OpInteropIndexerSettings::default());
        assert_eq!(settings.pull_interval_ms, Duration::from_millis(1000));
        assert_eq!(settings.batch_size, 500);
        assert_eq!(settings.failure_retry, FailureRetrySettings::default());
        assert!(settings.detect_unsafe_reorgs);
        assert_eq!(settings.expiry_window_secs, Duration::from_secs(604_800));
        assert_eq!(settings.expiry_check_interval_secs, Duration::from_secs(60));
    }

    /// The confirmation tag (`CONFIRMATION_TAG`) and the overlay are fixed in
    /// code. A deployment that still sets either key must fail at startup,
    /// not run with behavior it did not ask for.
    #[test]
    fn test_op_interop_settings_rejects_removed_keys() {
        for removed in [
            serde_json::json!({"confirmation_block_tag": "safe"}),
            serde_json::json!({"confirmation_block_tag": "finalized"}),
            serde_json::json!({"optimistic_overlay": true}),
            serde_json::json!({"optimistic_overlay": false}),
        ] {
            let result: Result<OpInteropIndexerSettings, _> =
                serde_json::from_value(removed.clone());
            assert!(
                result.is_err(),
                "{removed} must be rejected as an unknown key"
            );
        }
    }
}
