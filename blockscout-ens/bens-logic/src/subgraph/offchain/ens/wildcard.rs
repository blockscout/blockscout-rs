// SPDX-License-Identifier: LicenseRef-Blockscout

use super::ccip_read;
use crate::{
    metrics,
    protocols::{DomainNameOnProtocol, EnsLikeProtocol},
    subgraph::offchain::{offchain_resolution_to_resolve_result, OffchainResolution},
};
use anyhow::Context;
use tracing::instrument;

/// Check if `name` can be resolved using https://docs.ens.domains/ensip/10
/// Iterates over suffixed names and tries to find a resolver
/// Then resolve the name using CCIP-read
pub async fn maybe_wildcard_resolution(
    from_user: &DomainNameOnProtocol<'_>,
    ens: &EnsLikeProtocol,
) -> OffchainResolution {
    metrics::WILDCARD_RESOLVE_ATTEMPTS.inc();
    match try_wildcard_resolution(from_user, ens).await {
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

/// The registry picks the resolver: the index may lag behind it, and a
/// resolver it no longer points to proves nothing, neither an answer nor a
/// miss. Protocols with offchain resolution always have a registry, see
/// [`crate::protocols::Protocoler::initialize`]. Any error is returned as an
/// error, never as a miss.
#[instrument(level = "DEBUG", skip_all, fields(name = %from_user.inner.name()), ret)]
async fn try_wildcard_resolution(
    from_user: &DomainNameOnProtocol<'_>,
    ens: &EnsLikeProtocol,
) -> Result<OffchainResolution, anyhow::Error> {
    if ens.registry_contract.is_none() {
        return Ok(OffchainResolution::Unknown);
    }
    let resolver = ccip_read::get_resolver(from_user, ens)
        .await
        .context("get resolver from registry")?;
    if resolver.is_zero() {
        return Ok(OffchainResolution::NotFound);
    }
    let result = ccip_read::call_to_resolver(from_user, resolver)
        .await
        .context("resolve using ccip call")?;
    Ok(if result.addr.is_zero() {
        OffchainResolution::NotFound
    } else {
        OffchainResolution::Resolved(Box::new(offchain_resolution_to_resolve_result(
            from_user, result,
        )))
    })
}
