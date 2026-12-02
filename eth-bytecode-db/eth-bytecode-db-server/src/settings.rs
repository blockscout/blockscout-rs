// SPDX-License-Identifier: LicenseRef-Blockscout

use blockscout_service_launcher::{
    database::{
        DatabaseConnectOptionsSettings, DatabaseConnectSettings, DatabaseSettings,
        ReplicaDatabaseSettings,
    },
    launcher::{ConfigSettings, MetricsSettings, ServerSettings},
    tracing::{JaegerSettings, TracingSettings},
};
use serde::Deserialize;
use serde_with::{serde_as, DisplayFromStr, DurationSeconds};
use std::{collections::HashMap, time::Duration};

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default)]
    pub server: ServerSettings,
    #[serde(default)]
    pub metrics: MetricsSettings,
    #[serde(default)]
    pub tracing: TracingSettings,
    #[serde(default)]
    pub jaeger: JaegerSettings,

    pub database: DatabaseSettings,
    pub verifier: VerifierSettings,
    #[serde(default)]
    pub sourcify: SourcifySettings,
    #[serde(default)]
    pub sourcify_import: SourcifyImportSettings,
    #[serde(default)]
    pub verifier_alliance_database: VerifierAllianceDatabaseSettings,
    // Optional verifier alliance database read-only replica.
    // If provided, all search queries will be redirected to this database.
    #[serde(default)]
    pub verifier_alliance_replica_database: Option<ReplicaDatabaseSettings>,

    #[serde(default)]
    pub authorized_keys: HashMap<String, ApiKey>,
}

impl ConfigSettings for Settings {
    const SERVICE_NAME: &'static str = "ETH_BYTECODE_DB";
}

#[serde_as]
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VerifierSettings {
    #[serde_as(as = "DisplayFromStr")]
    pub http_url: url::Url,
    #[serde(default = "default_verifier_max_retries")]
    pub max_retries: u32,
    #[serde(default)]
    pub probe_url: bool,
}

fn default_verifier_max_retries() -> u32 {
    3
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct SourcifySettings {
    pub base_url: String,
    /// The maximum number of attempts to repeat requests in case of server side errors.
    pub max_retries: u32,
}

impl Default for SourcifySettings {
    fn default() -> Self {
        Self {
            base_url: "https://sourcify.dev/server/".to_string(),
            max_retries: 3,
        }
    }
}

/// Limits on the Sourcify import (Sourcify's verify-from-Etherscan endpoint)
/// that `SearchAllSources` starts when no source is found anywhere else.
#[serde_as]
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct SourcifyImportSettings {
    pub enabled: bool,
    /// Imports allowed to run at the same time; searches beyond it skip the import.
    pub max_concurrent: usize,
    /// Imports allowed to start per minute; searches beyond it skip the import.
    pub max_per_minute: u32,
    /// Upper bound on a single import, in seconds.
    #[serde_as(as = "DurationSeconds<u64>")]
    pub timeout: Duration,
    /// How long, in seconds, an address is not imported again after an attempt.
    #[serde_as(as = "DurationSeconds<u64>")]
    pub negative_cache_ttl: Duration,
}

impl Default for SourcifyImportSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_concurrent: 5,
            max_per_minute: 60,
            timeout: Duration::from_secs(30),
            negative_cache_ttl: Duration::from_secs(600),
        }
    }
}

#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct VerifierAllianceDatabaseSettings {
    pub enabled: bool,
    pub url: String,
    #[serde(default)]
    pub connect_options: DatabaseConnectOptionsSettings,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ApiKey {
    pub key: String,
}

impl Settings {
    pub fn default(database_url: String, verifier_http_url: url::Url) -> Self {
        Self {
            server: Default::default(),
            metrics: Default::default(),
            tracing: Default::default(),
            jaeger: Default::default(),
            database: DatabaseSettings {
                connect: DatabaseConnectSettings::Url(database_url),
                connect_options: Default::default(),
                create_database: false,
                run_migrations: false,
            },
            verifier: VerifierSettings {
                http_url: verifier_http_url,
                max_retries: 3,
                probe_url: false,
            },
            sourcify: Default::default(),
            sourcify_import: Default::default(),
            verifier_alliance_database: Default::default(),
            verifier_alliance_replica_database: Default::default(),
            authorized_keys: Default::default(),
        }
    }
}
