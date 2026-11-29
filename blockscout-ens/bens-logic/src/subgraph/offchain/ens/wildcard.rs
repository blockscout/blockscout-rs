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
        Ok(resolution) => {
            if matches!(resolution, OffchainResolution::Resolved(_)) {
                metrics::WILDCARD_RESOLVE_SUCCESS.inc();
            }
            resolution
        }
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

/// Resolves through the indexed resolver first. A miss is confirmed only by
/// the registry, since the index may lag behind it: a resolver it no longer
/// points to returning nothing proves nothing. Any error is returned as an
/// error, never as a miss.
#[instrument(level = "DEBUG", skip_all, fields(name = %from_user.inner.name()), ret)]
async fn try_wildcard_resolution(
    db: &PgPool,
    from_user: &DomainNameOnProtocol<'_>,
    ens: &EnsLikeProtocol,
) -> Result<OffchainResolution, anyhow::Error> {
    let name_options = from_user
        .inner
        .iter_parents_with_self()
        .map(|name| DomainNameOnProtocol::new(name, from_user.deployed_protocol))
        .collect::<Vec<_>>();
    let indexed = any_resolver_in_db(db, &name_options)
        .await?
        .map(|resolver| resolver.resolver_address);
    if let Some(resolver) = indexed {
        if let Some(result) = resolve_with(from_user, resolver).await? {
            return Ok(OffchainResolution::Resolved(Box::new(result)));
        }
    }

    // without a custom registry there is nothing to confirm a miss against
    if ens.registry_contract.is_none() {
        return Ok(OffchainResolution::Unknown);
    }
    let current = ccip_read::get_resolver(from_user, ens)
        .await
        .context("get resolver from registry")?;
    if current.is_zero() || indexed == Some(current) {
        return Ok(OffchainResolution::NotFound);
    }
    Ok(match resolve_with(from_user, current).await? {
        Some(result) => OffchainResolution::Resolved(Box::new(result)),
        None => OffchainResolution::NotFound,
    })
}

/// `None` when the resolver returns no address for the name.
async fn resolve_with(
    from_user: &DomainNameOnProtocol<'_>,
    resolver: Address,
) -> Result<Option<ResolveResult>, anyhow::Error> {
    let result = ccip_read::call_to_resolver(from_user, resolver)
        .await
        .context("resolve using ccip call")?;
    Ok((!result.addr.is_zero()).then(|| offchain_resolution_to_resolve_result(from_user, result)))
}

/// Looks only at resolvers graph-node indexed, see
/// [`subgraph::sql::find_indexed_resolvers`].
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
