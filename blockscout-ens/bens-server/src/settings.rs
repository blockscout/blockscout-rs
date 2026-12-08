// SPDX-License-Identifier: LicenseRef-Blockscout

use bens_logic::{
    protocols::{AddressResolveTechnique, ProtocolMeta, ProtocolSpecific, Tld},
    subgraph::DomainHistoryLimits,
};
use blockscout_service_launcher::{
    database::{
        DatabaseConnectOptionsSettings, DatabaseConnectSettings, DatabaseSettings,
        ReplicaDatabaseSettings,
    },
    launcher::{ConfigSettings, MetricsSettings, ServerSettings},
    tracing::{JaegerSettings, TracingSettings},
};
use nonempty::NonEmpty;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, path::PathBuf};
use url::Url;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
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
    #[serde(default)]
    pub subgraphs_reader: SubgraphsReaderSettings,
    pub database: DatabaseSettings,
    #[serde(default)]
    pub replica_database: Option<ReplicaDatabaseSettings>,
    #[serde(default = "default_swagger_path")]
    pub swagger_path: PathBuf,
}

impl ConfigSettings for Settings {
    const SERVICE_NAME: &'static str = "BENS";
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SubgraphsReaderSettings {
    #[serde(default)]
    pub protocols: HashMap<String, ProtocolSettings>,
    #[serde(default)]
    pub networks: HashMap<i64, NetworkSettings>,
    #[serde(default = "default_refresh_cache_schedule")]
    pub refresh_cache_schedule: String,
    #[serde(default)]
    pub refresh_cache_disabled: bool,
    /// Maximum number of protocols a single request may cover when the caller picks them:
    /// an explicit protocol list with the chain id omitted, or `all_protocols`.
    /// `null` disables the limit.
    #[serde(default = "default_max_protocols_from_user_input")]
    pub max_protocols_from_user_input: Option<usize>,
    /// Deadline in seconds for one domain history request, including the
    /// Blockscout calls for the transactions on the page.
    #[serde(default = "default_history_request_timeout")]
    pub history_request_timeout: u64,
    /// Domain history requests served at the same time; the rest get HTTP 429.
    #[serde(default = "default_max_concurrent_history_requests")]
    pub max_concurrent_history_requests: usize,
}

fn default_refresh_cache_schedule() -> String {
    "0 0 * * * *".to_string() // every hour
}

fn default_max_protocols_from_user_input() -> Option<usize> {
    Some(32)
}

fn default_history_request_timeout() -> u64 {
    DomainHistoryLimits::default().request_timeout.as_secs()
}

fn default_max_concurrent_history_requests() -> usize {
    DomainHistoryLimits::default().max_concurrent_requests
}

impl Default for SubgraphsReaderSettings {
    fn default() -> Self {
        Self {
            networks: Default::default(),
            protocols: Default::default(),
            refresh_cache_schedule: default_refresh_cache_schedule(),
            refresh_cache_disabled: false,
            max_protocols_from_user_input: default_max_protocols_from_user_input(),
            history_request_timeout: default_history_request_timeout(),
            max_concurrent_history_requests: default_max_concurrent_history_requests(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct ProtocolSettings {
    #[serde(default)]
    pub disabled: bool,
    pub tld_list: NonEmpty<Tld>,
    pub network_id: i64,
    pub subgraph_name: String,
    #[serde(default)]
    pub address_resolve_technique: AddressResolveTechnique,
    #[serde(default)]
    pub meta: ProtocolSettingsMeta,
    #[serde(default, rename = "specific")]
    pub protocol_specific: ProtocolSettingsSpecific,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ProtocolSettingsMeta(pub ProtocolMeta);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ProtocolSettingsSpecific(pub ProtocolSpecific);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct NetworkSettings {
    pub blockscout: BlockscoutSettings,
    #[serde(default)]
    pub use_protocols: Vec<String>,
    #[serde(default)]
    pub rpc_url: Option<Url>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct BlockscoutSettings {
    pub url: Url,
    /// Requests in flight to this Blockscout instance, shared by all BENS requests.
    #[serde(default = "default_max_concurrent_requests")]
    pub max_concurrent_requests: usize,
    #[serde(default = "default_blockscout_timeout")]
    pub timeout: u64,
}

fn default_blockscout_url() -> Url {
    "http://localhost:4000".parse().unwrap()
}

fn default_max_concurrent_requests() -> usize {
    5
}

fn default_blockscout_timeout() -> u64 {
    30
}

impl Default for BlockscoutSettings {
    fn default() -> Self {
        Self {
            url: default_blockscout_url(),
            max_concurrent_requests: default_max_concurrent_requests(),
            timeout: default_blockscout_timeout(),
        }
    }
}

fn default_swagger_path() -> PathBuf {
    blockscout_endpoint_swagger::default_swagger_path_from_service_name("bens")
}

impl Settings {
    pub fn default(database_url: String) -> Self {
        Self {
            server: Default::default(),
            metrics: Default::default(),
            tracing: Default::default(),
            jaeger: Default::default(),
            subgraphs_reader: Default::default(),
            database: DatabaseSettings {
                connect: DatabaseConnectSettings::Url(database_url),
                connect_options: DatabaseConnectOptionsSettings {
                    postgres_application_name: Some("BENS".into()),
                    postgres_statement_timeout: Some("60s".into()),
                    ..Default::default()
                },
                create_database: Default::default(),
                run_migrations: Default::default(),
            },
            replica_database: Default::default(),
            swagger_path: default_swagger_path(),
        }
    }
}
