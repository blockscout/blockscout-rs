// SPDX-License-Identifier: LicenseRef-Blockscout

use blockscout_service_launcher::{
    launcher::{MetricsSettings, ServerSettings},
    tracing::{JaegerSettings, TracingSettings},
};
use config::{Config, File};
use serde::{de, Deserialize};
use serde_with::serde_as;
use std::{num::NonZeroUsize, time::Duration};
use tokio::sync::Semaphore;

/// Wrapper under [`serde::de::IgnoredAny`] which implements
/// [`PartialEq`] and [`Eq`] for fields to be ignored.
#[derive(Copy, Clone, Debug, Default, Deserialize)]
struct IgnoredAny(de::IgnoredAny);

impl PartialEq for IgnoredAny {
    fn eq(&self, _other: &Self) -> bool {
        // We ignore that values, so they should not impact the equality
        true
    }
}

impl Eq for IgnoredAny {}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub server: ServerSettings,
    pub metrics: MetricsSettings,
    pub jaeger: JaegerSettings,
    pub tracing: TracingSettings,
    pub sol2uml: Sol2UmlSettings,

    // Is required as we deny unknown fields, but allow users provide
    // path to config through PREFIX__CONFIG env variable. If removed,
    // the setup would fail with `unknown field `config`, expected one of...`
    #[serde(rename = "config")]
    config_path: IgnoredAny,
}

impl Settings {
    pub fn new() -> anyhow::Result<Self> {
        let config_path = std::env::var("VISUALIZER__CONFIG");

        let mut builder = Config::builder();
        if let Ok(config_path) = config_path {
            builder = builder.add_source(File::with_name(&config_path));
        };
        // Use `__` so that it would be possible to address keys with underscores in names (e.g. `access_key`)
        builder =
            builder.add_source(config::Environment::with_prefix("VISUALIZER").separator("__"));

        let settings: Settings = builder.build()?.try_deserialize()?;

        settings.validate()?;

        Ok(settings)
    }

    fn validate(&self) -> anyhow::Result<()> {
        self.sol2uml.validate()
    }
}

/// Limits on the sol2uml processes spawned to render diagrams.
#[serde_as]
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Sol2UmlSettings {
    /// Maximum number of sol2uml processes running at the same time.
    /// Requests over the limit wait for a free slot.
    pub max_concurrent_processes: usize,
    /// Maximum time one request may spend waiting for a slot and running
    /// sol2uml. On expiry the process is killed and the request fails.
    #[serde_as(as = "serde_with::DurationSeconds<u64>")]
    pub timeout: Duration,
}

impl Default for Sol2UmlSettings {
    fn default() -> Self {
        Self {
            // Respects cgroup CPU quotas, so inside a container this is the
            // number of CPUs the pod is allowed to use.
            max_concurrent_processes: std::thread::available_parallelism()
                .map(NonZeroUsize::get)
                .unwrap_or(1),
            timeout: Duration::from_secs(30),
        }
    }
}

impl Sol2UmlSettings {
    fn validate(&self) -> anyhow::Result<()> {
        if self.max_concurrent_processes == 0 {
            anyhow::bail!("sol2uml.max_concurrent_processes must be positive");
        }
        if self.max_concurrent_processes > Semaphore::MAX_PERMITS {
            anyhow::bail!(
                "sol2uml.max_concurrent_processes must not exceed {}",
                Semaphore::MAX_PERMITS
            );
        }
        if self.timeout.is_zero() {
            anyhow::bail!("sol2uml.timeout must be positive");
        }
        Ok(())
    }
}
