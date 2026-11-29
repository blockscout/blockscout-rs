// SPDX-License-Identifier: LicenseRef-Blockscout

use super::OffchainResolution;
use crate::{
    protocols::{AddressResolveTechnique, DomainNameOnProtocol, ProtocolSpecific},
    subgraph::{
        offchain::{d3, ens},
        sql,
    },
};
use cached::{proc_macro::cached, Cached};
use sqlx::PgPool;
use std::time::Duration;

/// Upper bound for the network part of one offchain resolution: resolver
/// lookup, eth_calls and all CCIP gateway requests.
const OFFCHAIN_RESOLUTION_TIMEOUT: Duration = Duration::from_secs(15);

pub async fn offchain_resolve(
    db: &PgPool,
    from_user: &DomainNameOnProtocol<'_>,
) -> Result<(), anyhow::Error> {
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
    if maybe_domain_cached.was_cached {
        tracing::debug!(
            name = from_user.inner.name(),
            "domain was cached by ram cache, skip it"
        );
        return Ok(());
    }
    if let Err(err) = save_resolution(db, from_user, maybe_domain_cached.value).await {
        // the outcome is cached already: drop it, so that the next request
        // resolves again and retries the write instead of skipping it
        OFFCHAIN_RESOLVE_CACHED
            .lock()
            .await
            .cache_remove(&cache_key(from_user));
        return Err(err);
    }
    Ok(())
}

/// Known limitation: replicas resolve before taking the per-domain lock, so
/// the last writer wins even with an older outcome. A slow miss on one replica
/// can drop an answer another replica has just saved, or a slow answer can
/// overwrite a fresh miss. The other replica has its outcome cached and will
/// not write again for up to the cache lifetime. The window is a single
/// resolution of the same name on two replicas at once.
async fn save_resolution(
    db: &PgPool,
    from_user: &DomainNameOnProtocol<'_>,
    resolution: OffchainResolution,
) -> Result<(), anyhow::Error> {
    let protocol = from_user.deployed_protocol.protocol;
    match resolution {
        OffchainResolution::Resolved(result) => {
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
        OffchainResolution::NotFound => {
            tracing::debug!("domain not found with offchain resolution");
            forget_saved_resolution(db, from_user).await?;
        }
        OffchainResolution::Unknown => {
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

fn cache_key(from_user: &DomainNameOnProtocol<'_>) -> String {
    format!(
        "{}-{}",
        from_user.deployed_protocol.protocol.info.slug,
        from_user.inner.id()
    )
}

#[cached(
    key = "String",
    convert = r#"{ cache_key(from_user) }"#,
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
    use alloy::primitives::{address, Address};
    use nonempty::nonempty;
    use pretty_assertions::assert_eq;
    use std::{collections::HashMap, sync::Arc};
    use wiremock::{matchers::method, Mock, MockServer, Request, Respond, ResponseTemplate};

    const REGISTRY: Address = address!("00000000000c2e074ec69a0dfb2997ba6c7d2e1e");
    /// The resolver vitalik.eth has in the fixture.
    const INDEXED_RESOLVER: Address = address!("4976fb03c32e5b8cfe2b6ccb31c09ba78ebaba41");
    const NEW_RESOLVER: Address = address!("2222222222222222222222222222222222222222");
    const SAVED_ADDR: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NEW_ADDR: Address = address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    const REGISTRY_RESOLVER: [u8; 4] = [0x01, 0x78, 0xb8, 0xbf];
    const ADDR: [u8; 4] = [0x3b, 0x3b, 0x57, 0xde];

    /// Answers `eth_call` by callee and selector, with a zero word otherwise:
    /// no resolver, no wildcard support, no address.
    struct EthCalls(HashMap<(Address, [u8; 4]), Address>);

    impl Respond for EthCalls {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let call = &body["params"][0];
            let to: Address = call["to"].as_str().unwrap().parse().unwrap();
            let data = call["input"].as_str().or(call["data"].as_str()).unwrap();
            let data = alloy::hex::decode(data).unwrap();
            let selector: [u8; 4] = data[..4].try_into().unwrap();
            let answer = self
                .0
                .get(&(to, selector))
                .copied()
                .unwrap_or(Address::ZERO);
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": body["id"],
                "result": answer.into_word(),
            }))
        }
    }

    async fn rpc_failing() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        server
    }

    async fn rpc_answering(answers: &[((Address, [u8; 4]), Address)]) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(EthCalls(answers.iter().copied().collect()))
            .mount(&server)
            .await;
        server
    }

    /// ENS-like protocol over the fixture schema. Each test passes its own
    /// slug, because outcomes are cached process-wide by slug and name.
    async fn setup(slug: &str, registry: Option<Address>, rpc: &MockServer) -> (Protocol, Network) {
        let protocol = Protocol {
            info: ProtocolInfo {
                slug: slug.to_string(),
                network_id: 1,
                tld_list: nonempty![Tld::new("eth")],
                protocol_specific: ProtocolSpecific::EnsLike(EnsLikeProtocol {
                    registry_contract: registry,
                    ..Default::default()
                }),
                ..Default::default()
            },
            subgraph_schema: "sgd1".to_string(),
        };
        let network = Network {
            network_id: 1,
            blockscout_client: Arc::new(mocked_blockscout_client().await),
            use_protocols: vec![slug.to_string()],
            rpc_url: Some(rpc.uri().parse().unwrap()),
        };
        (protocol, network)
    }

    /// A name under vitalik.eth, whose indexed resolver serves it by wildcard.
    fn subname<'a>(protocol: &'a Protocol, network: &'a Network) -> DomainNameOnProtocol<'a> {
        let deployed = DeployedProtocol {
            protocol,
            deployment_network: network,
        };
        DomainNameOnProtocol::from_str("sub.vitalik.eth", deployed).unwrap()
    }

    async fn save(pool: &PgPool, name: &DomainNameOnProtocol<'_>) {
        sqlx::query("SELECT setval('sgd1.domain_vid_seq', (SELECT max(vid) FROM sgd1.domain))")
            .execute(pool)
            .await
            .unwrap();
        let domain = CreationDomain {
            id: name.inner.id().to_string(),
            name: Some(name.inner.name().to_string()),
            resolved_address: Some(SAVED_ADDR.to_string()),
            owner: Address::ZERO.to_string(),
            stored_offchain: true,
            resolved_with_wildcard: true,
            ..Default::default()
        };
        sql::upsert_offchain_domain(pool, domain, name.deployed_protocol.protocol)
            .await
            .unwrap();
    }

    async fn saved_addresses(pool: &PgPool, name: &DomainNameOnProtocol<'_>) -> Vec<String> {
        sqlx::query_scalar("SELECT resolved_address FROM sgd1.domain WHERE id = $1")
            .bind(name.inner.id())
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn failed_resolution_keeps_saved_answer(pool: PgPool) {
        let rpc = rpc_failing().await;
        let (protocol, network) = setup("ens-failed-resolution", Some(REGISTRY), &rpc).await;
        let name = subname(&protocol, &network);
        save(&pool, &name).await;

        offchain_resolve(&pool, &name).await.unwrap();
        assert_eq!(saved_addresses(&pool, &name).await, vec![SAVED_ADDR]);
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn miss_confirmed_by_registry_drops_saved_answer(pool: PgPool) {
        // the indexed resolver and the registry both return nothing
        let rpc = rpc_answering(&[]).await;
        let (protocol, network) = setup("ens-confirmed-miss", Some(REGISTRY), &rpc).await;
        let name = subname(&protocol, &network);
        save(&pool, &name).await;

        offchain_resolve(&pool, &name).await.unwrap();
        assert_eq!(saved_addresses(&pool, &name).await, Vec::<String>::new());
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn miss_without_registry_keeps_saved_answer(pool: PgPool) {
        let rpc = rpc_answering(&[]).await;
        let (protocol, network) = setup("ens-no-registry", None, &rpc).await;
        let name = subname(&protocol, &network);
        save(&pool, &name).await;

        offchain_resolve(&pool, &name).await.unwrap();
        assert_eq!(saved_addresses(&pool, &name).await, vec![SAVED_ADDR]);
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn lagging_index_falls_back_to_registry_resolver(pool: PgPool) {
        // the index still points to the fixture resolver of vitalik.eth, which
        // returns nothing, while the registry already moved to NEW_RESOLVER
        let rpc = rpc_answering(&[
            ((REGISTRY, REGISTRY_RESOLVER), NEW_RESOLVER),
            ((NEW_RESOLVER, ADDR), NEW_ADDR),
        ])
        .await;
        let (protocol, network) = setup("ens-lagging-index", Some(REGISTRY), &rpc).await;
        let name = subname(&protocol, &network);
        save(&pool, &name).await;

        offchain_resolve(&pool, &name).await.unwrap();
        assert_eq!(
            saved_addresses(&pool, &name).await,
            vec![NEW_ADDR.to_string().to_lowercase()]
        );
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn stale_indexed_resolver_cannot_keep_an_answer(pool: PgPool) {
        // the subgraph is behind: the registry already removed the resolver,
        // which still answers for the name
        let rpc = rpc_answering(&[((INDEXED_RESOLVER, ADDR), NEW_ADDR)]).await;
        let (protocol, network) = setup("ens-stale-index", Some(REGISTRY), &rpc).await;
        let name = subname(&protocol, &network);
        save(&pool, &name).await;

        offchain_resolve(&pool, &name).await.unwrap();
        assert_eq!(saved_addresses(&pool, &name).await, Vec::<String>::new());
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn failed_cleanup_is_retried(pool: PgPool) {
        let rpc = rpc_answering(&[]).await;
        let (protocol, network) = setup("ens-failed-cleanup", Some(REGISTRY), &rpc).await;
        let name = subname(&protocol, &network);
        save(&pool, &name).await;

        sqlx::raw_sql(
            "CREATE FUNCTION fail_delete() RETURNS trigger AS $$ \
             BEGIN RAISE EXCEPTION 'delete failed'; END $$ LANGUAGE plpgsql; \
             CREATE TRIGGER fail_delete BEFORE DELETE ON sgd1.domain \
             FOR EACH ROW EXECUTE FUNCTION fail_delete();",
        )
        .execute(&pool)
        .await
        .unwrap();
        offchain_resolve(&pool, &name).await.unwrap_err();
        assert_eq!(saved_addresses(&pool, &name).await, vec![SAVED_ADDR]);

        sqlx::raw_sql("DROP TRIGGER fail_delete ON sgd1.domain")
            .execute(&pool)
            .await
            .unwrap();
        // the miss was not left in the cache, so the cleanup runs again
        offchain_resolve(&pool, &name).await.unwrap();
        assert_eq!(saved_addresses(&pool, &name).await, Vec::<String>::new());
    }
}
