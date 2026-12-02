// SPDX-License-Identifier: LicenseRef-Blockscout

//! The Sourcify import that `SearchAllSources` starts when no source is found
//! anywhere else, and its admission control. Sourcify fetches the contract from
//! Etherscan, verifies it, and eth-bytecode-db saves the resulting ABI.
//!
//! The search route is anonymous, while each import submits a job to Sourcify
//! and may hold a verifier connection for a long time. Without limits anyone can
//! fan out imports by searching for random addresses and exhaust the Sourcify
//! rate limit shared by every explorer behind this service. An import is
//! therefore only started when the address has not been tried recently, a
//! concurrency slot is free and the per-minute budget is not spent; otherwise
//! the search simply returns what it found.
//!
//! To keep each admission worth exactly one import:
//! - chain id and address are validated and canonicalized before admission,
//!   and only the canonical values are forwarded, so differently spelled
//!   requests for one contract share a negative-cache entry;
//! - the verifier is called without automatic retries;
//! - an admitted import runs in a background task that holds its concurrency
//!   slot until the import finishes (up to [`MAX_IMPORT_DURATION`]). The search
//!   only waits for it up to the configured timeout, so a slow import no longer
//!   frees its slot while the verifier is still working on it.

use crate::{
    proto::{Source, VerifyResponse},
    settings::SourcifyImportSettings,
    types::VerifyResponseWrapper,
};
use alloy_primitives::Address;
use eth_bytecode_db::verification::{self, sourcify_from_etherscan};
use std::{
    collections::HashMap,
    str::FromStr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The negative cache is swept of expired entries once it grows past this size.
/// Entries are only added for admitted imports, so its size is bounded by
/// `max_per_minute * negative_cache_ttl` anyway; the sweep just keeps it from
/// holding expired keys indefinitely.
const NEGATIVE_CACHE_SWEEP_THRESHOLD: usize = 10_000;

const RATE_WINDOW: Duration = Duration::from_secs(60);

/// Hard upper bound on a single import running in the background, after which
/// it is abandoned and its concurrency slot released. The verifier gives up on
/// a Sourcify job after about two minutes of polling, so this is only reached
/// if the verifier hangs.
pub const MAX_IMPORT_DURATION: Duration = Duration::from_secs(300);

/// Canonical identity of a contract to import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContractKey {
    pub chain_id: u64,
    pub address: Address,
}

impl ContractKey {
    /// Parses the chain id and address of a search request. Returns `None` if
    /// either is not valid, in which case nothing should be imported.
    pub fn parse(chain_id: &str, address: &str) -> Option<Self> {
        let chain_id = u64::from_str(chain_id).ok().filter(|id| *id != 0)?;
        let address = Address::from_str(address).ok()?;
        Some(Self { chain_id, address })
    }

    fn chain_id_string(&self) -> String {
        self.chain_id.to_string()
    }

    fn address_string(&self) -> String {
        self.address.to_string().to_lowercase()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    Disabled,
    InvalidRequest,
    RecentlyAttempted,
    TooManyConcurrent,
    RateLimited,
}

impl Rejection {
    pub fn as_str(&self) -> &'static str {
        match self {
            Rejection::Disabled => "disabled",
            Rejection::InvalidRequest => "invalid chain id or address",
            Rejection::RecentlyAttempted => "recently attempted",
            Rejection::TooManyConcurrent => "too many concurrent imports",
            Rejection::RateLimited => "rate limited",
        }
    }
}

/// Held for the duration of an admitted import; releases its concurrency slot on drop.
#[derive(Debug)]
pub struct ImportPermit {
    _permit: OwnedSemaphorePermit,
}

#[derive(Debug)]
struct State {
    /// Key -> instant the entry expires at.
    attempted: HashMap<ContractKey, Instant>,
    window_start: Instant,
    window_count: u32,
}

#[derive(Debug)]
pub struct SourcifyImportLimiter {
    enabled: bool,
    negative_cache_ttl: Duration,
    max_per_minute: u32,
    semaphore: Arc<Semaphore>,
    state: Mutex<State>,
}

impl SourcifyImportLimiter {
    pub fn new(settings: &SourcifyImportSettings) -> Self {
        Self {
            enabled: settings.enabled,
            negative_cache_ttl: settings.negative_cache_ttl,
            max_per_minute: settings.max_per_minute,
            semaphore: Arc::new(Semaphore::new(settings.max_concurrent)),
            state: Mutex::new(State {
                attempted: HashMap::new(),
                window_start: Instant::now(),
                window_count: 0,
            }),
        }
    }

    /// Decides whether an import for the given contract may start now.
    ///
    /// On admission the contract is recorded as attempted, so repeated and
    /// concurrent searches for it skip the import until the entry expires,
    /// whatever the import's outcome. A successful import is visible through
    /// the regular Sourcify lookup afterwards, so nothing is lost by that.
    pub fn try_admit(&self, key: ContractKey) -> Result<ImportPermit, Rejection> {
        self.try_admit_at(key, Instant::now())
    }

    fn try_admit_at(&self, key: ContractKey, now: Instant) -> Result<ImportPermit, Rejection> {
        if !self.enabled {
            return Err(Rejection::Disabled);
        }

        let mut state = self.state.lock().expect("sourcify import state poisoned");

        if state
            .attempted
            .get(&key)
            .is_some_and(|expires_at| *expires_at > now)
        {
            return Err(Rejection::RecentlyAttempted);
        }

        let permit = self
            .semaphore
            .clone()
            .try_acquire_owned()
            .map_err(|_| Rejection::TooManyConcurrent)?;

        if now.duration_since(state.window_start) >= RATE_WINDOW {
            state.window_start = now;
            state.window_count = 0;
        }
        if state.window_count >= self.max_per_minute {
            return Err(Rejection::RateLimited);
        }
        state.window_count += 1;

        if state.attempted.len() >= NEGATIVE_CACHE_SWEEP_THRESHOLD {
            state.attempted.retain(|_, expires_at| *expires_at > now);
        }
        state.attempted.insert(key, now + self.negative_cache_ttl);

        Ok(ImportPermit { _permit: permit })
    }
}

/// Runs admitted Sourcify imports.
pub struct SourcifyImporter {
    limiter: SourcifyImportLimiter,
    /// Verification client whose verifier HTTP client makes no automatic
    /// retries, so that one admission results in at most one import request.
    client: verification::Client,
    wait_timeout: Duration,
}

impl SourcifyImporter {
    /// `client` must not retry verifier requests automatically.
    pub fn new(settings: &SourcifyImportSettings, client: verification::Client) -> Self {
        Self {
            limiter: SourcifyImportLimiter::new(settings),
            client,
            wait_timeout: settings.timeout,
        }
    }

    /// Asks Sourcify to import the contract from Etherscan, if the limiter
    /// admits it. The search route is anonymous, so the import is best-effort:
    /// when it is not admitted, fails or does not finish within the wait
    /// timeout, the search just returns no Sourcify source.
    pub async fn import(&self, chain_id: &str, contract_address: &str) -> Option<Source> {
        let admission = ContractKey::parse(chain_id, contract_address)
            .ok_or(Rejection::InvalidRequest)
            .and_then(|key| Ok((key, self.limiter.try_admit(key)?)));
        let (key, permit) = match admission {
            Ok(admitted) => admitted,
            Err(rejection) => {
                tracing::debug!(
                    contract_address = contract_address,
                    chain_id = chain_id,
                    reason = rejection.as_str(),
                    "sourcify import skipped"
                );
                return None;
            }
        };

        tracing::info!(
            contract_address = contract_address,
            chain_id = chain_id,
            "no sources have been found neither in eth-bytecode-db, nor in verifier-alliance, nor in sourcify.\
            Asking sourcify to import it from etherscan"
        );
        let verification_request = sourcify_from_etherscan::VerificationRequest {
            address: key.address_string(),
            chain: key.chain_id_string(),
        };
        let client = self.client.clone();
        // The task keeps running, and keeps its slot, if the search stops
        // waiting for it or is itself cancelled.
        let import = tokio::spawn(async move {
            let _permit = permit;
            let result = tokio::time::timeout(
                MAX_IMPORT_DURATION,
                sourcify_from_etherscan::verify(client, verification_request),
            )
            .await;
            if result.is_err() {
                tracing::warn!(
                    contract_address = key.address_string(),
                    chain_id = key.chain_id,
                    "sourcify import abandoned after {MAX_IMPORT_DURATION:?}"
                );
            }
            result
        });

        match tokio::time::timeout(self.wait_timeout, import).await {
            Ok(Ok(Ok(Ok(source)))) => {
                let response: VerifyResponse = VerifyResponseWrapper::ok(source).into();
                response.source
            }
            // Failed, abandoned, or the task panicked.
            Ok(Ok(Ok(Err(_)))) | Ok(Ok(Err(_))) | Ok(Err(_)) => None,
            Err(_elapsed) => {
                tracing::info!(
                    contract_address = contract_address,
                    chain_id = chain_id,
                    "sourcify import still running; search returns without it"
                );
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDRESS: &str = "0x86797c973a67BB3641deE95b3C04075aA809c908";

    fn settings() -> SourcifyImportSettings {
        SourcifyImportSettings {
            enabled: true,
            max_concurrent: 2,
            max_per_minute: 3,
            timeout: Duration::from_secs(30),
            negative_cache_ttl: Duration::from_secs(600),
        }
    }

    fn key(chain_id: u64, i: usize) -> ContractKey {
        ContractKey {
            chain_id,
            address: Address::from_str(&format!("0x{i:040x}")).unwrap(),
        }
    }

    #[test]
    fn contract_key_is_canonical() {
        let canonical = ContractKey::parse("1", ADDRESS).unwrap();
        for (chain_id, address) in [
            ("1", ADDRESS.to_lowercase()),
            ("1", ADDRESS.to_uppercase().replace("0X", "0x")),
            ("1", ADDRESS.trim_start_matches("0x").to_string()),
            ("01", ADDRESS.to_string()),
            ("+1", ADDRESS.to_string()),
        ] {
            assert_eq!(
                Some(canonical),
                ContractKey::parse(chain_id, &address),
                "chain_id={chain_id}, address={address}"
            );
        }
        assert_eq!("1", canonical.chain_id_string());
        assert_eq!(ADDRESS.to_lowercase(), canonical.address_string());
    }

    #[test]
    fn contract_key_rejects_invalid_input() {
        for (chain_id, address) in [
            ("./1", ADDRESS),
            ("x/../1", ADDRESS),
            (" 1", ADDRESS),
            ("0", ADDRESS),
            ("-1", ADDRESS),
            ("", ADDRESS),
            ("1", "0x1234"),
            ("1", "../0x86797c973a67BB3641deE95b3C04075aA809c908"),
            ("1", ""),
        ] {
            assert_eq!(
                None,
                ContractKey::parse(chain_id, address),
                "chain_id={chain_id}, address={address}"
            );
        }
    }

    #[test]
    fn disabled_rejects_everything() {
        let limiter = SourcifyImportLimiter::new(&SourcifyImportSettings {
            enabled: false,
            ..settings()
        });
        assert_eq!(
            Rejection::Disabled,
            limiter.try_admit(key(1, 1)).unwrap_err()
        );
    }

    #[test]
    fn same_contract_is_not_retried_until_ttl_expires() {
        let limiter = SourcifyImportLimiter::new(&settings());
        let now = Instant::now();

        drop(limiter.try_admit_at(key(1, 1), now).expect("first attempt"));

        assert_eq!(
            Rejection::RecentlyAttempted,
            limiter.try_admit_at(key(1, 1), now).unwrap_err()
        );
        // Another chain is a different contract.
        limiter
            .try_admit_at(key(10, 1), now)
            .expect("other chain admitted");

        let after_ttl = now + Duration::from_secs(601);
        limiter
            .try_admit_at(key(1, 1), after_ttl)
            .expect("admitted again after ttl");
    }

    #[test]
    fn concurrent_imports_are_capped() {
        let limiter = SourcifyImportLimiter::new(&settings());
        let now = Instant::now();

        let first = limiter.try_admit_at(key(1, 1), now).unwrap();
        let _second = limiter.try_admit_at(key(1, 2), now).unwrap();
        assert_eq!(
            Rejection::TooManyConcurrent,
            limiter.try_admit_at(key(1, 3), now).unwrap_err()
        );

        // A rejected address is not recorded as attempted.
        drop(first);
        limiter.try_admit_at(key(1, 3), now).expect("slot released");
    }

    #[test]
    fn imports_per_minute_are_capped() {
        let limiter = SourcifyImportLimiter::new(&settings());
        let now = Instant::now();

        for i in 0..3 {
            drop(limiter.try_admit_at(key(1, i), now).unwrap());
        }
        assert_eq!(
            Rejection::RateLimited,
            limiter.try_admit_at(key(1, 3), now).unwrap_err()
        );

        // A rate-limited address is not recorded as attempted either.
        let next_window = now + RATE_WINDOW;
        limiter
            .try_admit_at(key(1, 3), next_window)
            .expect("new window");
    }

    #[test]
    fn expired_entries_are_swept() {
        let limiter = SourcifyImportLimiter::new(&SourcifyImportSettings {
            max_per_minute: u32::MAX,
            max_concurrent: 1,
            ..settings()
        });
        let now = Instant::now();
        for i in 0..NEGATIVE_CACHE_SWEEP_THRESHOLD {
            drop(limiter.try_admit_at(key(1, i), now).unwrap());
        }

        let later = now + Duration::from_secs(601);
        drop(
            limiter
                .try_admit_at(key(1, NEGATIVE_CACHE_SWEEP_THRESHOLD), later)
                .unwrap(),
        );
        assert_eq!(1, limiter.state.lock().unwrap().attempted.len());
    }
}
