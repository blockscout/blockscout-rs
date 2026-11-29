// SPDX-License-Identifier: LicenseRef-Blockscout

use super::OffchainResolution;
use crate::{
    protocols::{AddressResolveTechnique, DomainNameOnProtocol, ProtocolSpecific},
    subgraph::{
        offchain::{d3, ens},
        sql,
    },
};
use cached::proc_macro::cached;
use sqlx::PgPool;
use std::time::Duration;

/// Upper bound for the network part of one offchain resolution: resolver
/// lookup, eth_calls and all CCIP gateway requests.
const OFFCHAIN_RESOLUTION_TIMEOUT: Duration = Duration::from_secs(15);

pub async fn offchain_resolve(
    db: &PgPool,
    from_user: &DomainNameOnProtocol<'_>,
) -> Result<(), anyhow::Error> {
    let protocol = from_user.deployed_protocol.protocol;
    let maybe_domain_cached = match tokio::time::timeout(
        OFFCHAIN_RESOLUTION_TIMEOUT,
        offchain_resolve_cached(db, from_user),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => {
            tracing::warn!(
                name = from_user.inner.name(),
                timeout =? OFFCHAIN_RESOLUTION_TIMEOUT,
                "offchain resolution timed out"
            );
            // nothing confirmed: keep what was saved, the next request
            // tries again since a timed out resolution is not cached
            return Ok(());
        }
    };
    match maybe_domain_cached {
        cached::Return {
            was_cached: true, ..
        } => {
            tracing::debug!(
                name = from_user.inner.name(),
                "domain was cached by ram cache, skip it"
            );
        }
        cached::Return {
            value: OffchainResolution::Resolved(result),
            ..
        } => {
            tracing::info!(
                id = result.domain.id,
                name = result.domain.name,
                "found domain with offchain resolution, save it"
            );
            let result = *result;
            sql::upsert_offchain_domain(db, result.domain, protocol).await?;
            if protocol.info.address_resolve_technique == AddressResolveTechnique::Addr2Name {
                if let Some(reverse_record) = result.maybe_reverse_record {
                    sql::create_or_update_reverse_record_in_addr2name(db, reverse_record, protocol)
                        .await?;
                }
            }
        }
        cached::Return {
            value: OffchainResolution::NotFound,
            ..
        } => {
            tracing::debug!("domain not found with offchain resolution");
            forget_saved_resolution(db, from_user).await?;
        }
        cached::Return {
            value: OffchainResolution::Unknown,
            ..
        } => {
            tracing::debug!("offchain resolution confirmed nothing, keep saved data");
        }
    };
    Ok(())
}

async fn forget_saved_resolution(
    db: &PgPool,
    from_user: &DomainNameOnProtocol<'_>,
) -> Result<(), anyhow::Error> {
    let protocol = from_user.deployed_protocol.protocol;
    let changed = sql::forget_offchain_domain(db, from_user.inner.id(), protocol).await?;
    if changed > 0 {
        tracing::info!(
            id = from_user.inner.id(),
            name = from_user.inner.name(),
            rows = changed,
            "domain no longer resolves offchain, dropped the saved resolution"
        );
    }
    Ok(())
}

#[cached(
    key = "String",
    convert = r#"{
            format!("{}-{}",  from_user.deployed_protocol.protocol.info.slug, from_user.inner.id())
        }"#,
    time = 900, // 15 * 60 seconds = 15 minutes
    size = 500,
    // no `sync_writes`: it holds the cache lock for the whole resolution and
    // serializes all of them; duplicates are deduplicated per name by the
    // caller instead
    with_cached_flag = true,
)]
async fn offchain_resolve_cached(
    db: &PgPool,
    from_user: &DomainNameOnProtocol<'_>,
) -> cached::Return<OffchainResolution> {
    let info = &from_user.deployed_protocol.protocol.info;
    let result = match &info.protocol_specific {
        ProtocolSpecific::EnsLike(ens) => ens::maybe_wildcard_resolution(db, from_user, ens).await,
        ProtocolSpecific::D3Connect(d3) => {
            d3::maybe_offchain_resolution(db, from_user, d3, &info.address_resolve_technique).await
        }
        // infinity name doesn't support offchain resolution
        ProtocolSpecific::InfinityName(_) => OffchainResolution::Unknown,
    };
    cached::Return::new(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        entity::subgraph::domain::CreationDomain,
        protocols::{DeployedProtocol, EnsLikeProtocol, Network, Protocol, ProtocolInfo, Tld},
        test_utils::mocked_blockscout_client,
    };
    use nonempty::nonempty;
    use std::sync::Arc;

    /// ENS-like protocol over the fixture schema. Its RPC is a mock server
    /// with no eth-rpc route, so every call fails. Each test passes its own
    /// slug, because results are cached process-wide by slug and name.
    async fn setup(slug: &str) -> (Protocol, Network) {
        let protocol = Protocol {
            info: ProtocolInfo {
                slug: slug.to_string(),
                network_id: 1,
                tld_list: nonempty![Tld::new("eth")],
                protocol_specific: ProtocolSpecific::EnsLike(EnsLikeProtocol::default()),
                ..Default::default()
            },
            subgraph_schema: "sgd1".to_string(),
        };
        let network = Network {
            network_id: 1,
            blockscout_client: Arc::new(mocked_blockscout_client().await),
            use_protocols: vec![slug.to_string()],
            rpc_url: None,
        };
        (protocol, network)
    }

    async fn save(pool: &PgPool, name: &DomainNameOnProtocol<'_>) {
        sqlx::query("SELECT setval('sgd1.domain_vid_seq', (SELECT max(vid) FROM sgd1.domain))")
            .execute(pool)
            .await
            .unwrap();
        let domain = CreationDomain {
            id: name.inner.id().to_string(),
            name: Some(name.inner.name().to_string()),
            resolved_address: Some("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
            owner: "0x0000000000000000000000000000000000000000".to_string(),
            stored_offchain: true,
            resolved_with_wildcard: true,
            ..Default::default()
        };
        sql::upsert_offchain_domain(pool, domain, name.deployed_protocol.protocol)
            .await
            .unwrap();
    }

    async fn saved_rows(pool: &PgPool, name: &DomainNameOnProtocol<'_>) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM sgd1.domain WHERE id = $1")
            .bind(name.inner.id())
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn failed_resolution_keeps_saved_answer(pool: PgPool) {
        let (protocol, network) = setup("ens-failed-resolution").await;
        let deployed = DeployedProtocol {
            protocol: &protocol,
            deployment_network: &network,
        };
        // the parent's indexed resolver is found, the call to it fails
        let name = DomainNameOnProtocol::from_str("sub.vitalik.eth", deployed).unwrap();
        save(&pool, &name).await;

        offchain_resolve(&pool, &name).await.unwrap();
        assert_eq!(saved_rows(&pool, &name).await, 1);
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn confirmed_negative_drops_saved_answer(pool: PgPool) {
        let (protocol, network) = setup("ens-confirmed-negative").await;
        let deployed = DeployedProtocol {
            protocol: &protocol,
            deployment_network: &network,
        };
        // no resolver in the database, and no registry to ask
        let name = DomainNameOnProtocol::from_str("sub.unknown-name.eth", deployed).unwrap();
        save(&pool, &name).await;

        offchain_resolve(&pool, &name).await.unwrap();
        assert_eq!(saved_rows(&pool, &name).await, 0);
    }
}
