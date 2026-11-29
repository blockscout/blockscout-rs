// SPDX-License-Identifier: LicenseRef-Blockscout

use super::ccip_read;
use crate::{
    metrics,
    protocols::{DomainNameOnProtocol, EnsLikeProtocol},
    subgraph::{
        self,
        offchain::{offchain_resolution_to_resolve_result, OffchainResolution, ResolveResult},
        ResolverInSubgraph,
    },
};
use alloy::primitives::Address;
use anyhow::Context;
use sqlx::PgPool;
use std::str::FromStr;
use tracing::instrument;

/// Check if `name` can be resolved using https://docs.ens.domains/ensip/10
/// Iterates over suffixed names and tries to find a resolver
/// Then resolve the name using CCIP-read
pub async fn maybe_wildcard_resolution(
    db: &PgPool,
    from_user: &DomainNameOnProtocol<'_>,
    ens: &EnsLikeProtocol,
) -> OffchainResolution {
    metrics::WILDCARD_RESOLVE_ATTEMPTS.inc();
    match try_wildcard_resolution(db, from_user, ens).await {
        Ok(Some(result)) => {
            metrics::WILDCARD_RESOLVE_SUCCESS.inc();
            OffchainResolution::Resolved(Box::new(result))
        }
        Ok(None) => OffchainResolution::NotFound,
        Err(err) => {
            tracing::error!(
                name = from_user.inner.name(),
                error = ?err,
                "error while trying wildcard resolution"
            );
            OffchainResolution::Unknown
        }
    }
}

#[instrument(level = "DEBUG", skip_all, fields(name = %from_user.inner.name()), ret)]
async fn try_wildcard_resolution(
    db: &PgPool,
    from_user: &DomainNameOnProtocol<'_>,
    ens: &EnsLikeProtocol,
) -> Result<Option<ResolveResult>, anyhow::Error> {
    let Some(resolver_address) = any_resolver(db, from_user, ens).await? else {
        return Ok(None);
    };
    let result = ccip_read::call_to_resolver(from_user, resolver_address)
        .await
        .context("resolve using ccip call")?;
    if !result.addr.is_zero() {
        Ok(Some(offchain_resolution_to_resolve_result(
            from_user, result,
        )))
    } else {
        Ok(None)
    }
}

#[instrument(level = "DEBUG", skip_all, fields(name = %from_user.inner.name()), ret)]
async fn any_resolver(
    db: &PgPool,
    from_user: &DomainNameOnProtocol<'_>,
    ens: &EnsLikeProtocol,
) -> Result<Option<Address>, anyhow::Error> {
    let name_options = from_user
        .inner
        .iter_parents_with_self()
        .map(|name| DomainNameOnProtocol::new(name, from_user.deployed_protocol))
        .collect::<Vec<_>>();
    // try to find resolver in db
    let maybe_domain_with_resolver = any_resolver_in_db(db, &name_options).await?;
    if let Some(resolver) = maybe_domain_with_resolver {
        return Ok(Some(resolver.resolver_address));
    } else if ens.registry_contract.is_some() {
        // try to find resolver on chain.
        // if custom registry is set, we can try to find resolver in registry
        if let Some(resolver_address) = any_resolver_rpc(name_options, ens).await? {
            return Ok(Some(resolver_address));
        }
    };

    Ok(None)
}

/// An RPC error is returned as an error, not as "no resolver": only a
/// confirmed negative may drop an answer saved earlier.
async fn any_resolver_rpc(
    names: Vec<DomainNameOnProtocol<'_>>,
    ens: &EnsLikeProtocol,
) -> Result<Option<Address>, anyhow::Error> {
    for name in names {
        let resolver = ccip_read::get_resolver(&name, ens).await?;
        if !resolver.is_zero() {
            return Ok(Some(resolver));
        }
    }
    Ok(None)
}

/// Looks only at resolvers graph-node indexed. A row BENS saved carries the
/// resolver that answered last time, possibly a parent's, and must not pin
/// the name to it once the parent switches resolvers.
async fn any_resolver_in_db(
    db: &PgPool,
    names: &[DomainNameOnProtocol<'_>],
) -> Result<Option<ResolverInSubgraph>, anyhow::Error> {
    let Some(first) = names.first() else {
        return Ok(None);
    };
    let ids = names
        .iter()
        .map(|name| name.inner.id().to_string())
        .collect::<Vec<_>>();
    let indexed = subgraph::sql::find_indexed_resolvers(db, first.deployed_protocol.protocol, &ids)
        .await
        .context("searching parents in db")?;

    for name in names {
        let maybe_resolver = indexed
            .iter()
            .filter(|(id, _)| id == name.inner.id())
            .find_map(|(_, resolver)| ResolverInSubgraph::from_str(resolver).ok());
        if let Some(resolver) = maybe_resolver {
            return Ok(Some(resolver));
        }
    }
    Ok(None)
}
