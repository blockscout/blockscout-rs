// SPDX-License-Identifier: LicenseRef-Blockscout

use crate::protocols::{hash_name::CustomDomainIdGenerator, DeployedProtocol};
use alloy::{
    providers::{ProviderBuilder, RootProvider},
    transports::BoxTransport,
};
use alloy_ccip_read::{CCIPReader, GatewayClient, GatewayPolicy};
use std::{sync::LazyLock, time::Duration};

pub type Reader = CCIPReader<RootProvider<BoxTransport>, CustomDomainIdGenerator>;

/// Gateway URLs come from resolver contracts, so anyone who controls a
/// resolver picks where BENS sends requests. The policy keeps those requests
/// on public https endpoints and bounds their cost.
fn gateway_policy() -> GatewayPolicy {
    GatewayPolicy {
        allowed_schemes: vec!["https".to_string()],
        allow_non_public_addresses: false,
        max_urls: 4,
        max_redirects: 2,
        max_response_bytes: 256 * 1024,
        request_timeout: Duration::from_secs(5),
        max_concurrent_dns_lookups: 8,
    }
}

/// Maximum number of `OffchainLookup` rounds (eth_call -> gateway -> callback)
/// for a single call.
const MAX_CCIP_LOOKUPS: u8 = 4;

/// Shared so that connection pools and TLS setup are reused across lookups.
static GATEWAY_CLIENT: LazyLock<GatewayClient> = LazyLock::new(|| {
    GatewayClient::new(gateway_policy()).expect("ccip gateway client config is valid")
});

pub fn reader_from_protocol(d: &DeployedProtocol) -> Reader {
    let domain_id_provider =
        CustomDomainIdGenerator::new(d.protocol.info.protocol_specific.empty_label_hash());

    let provider = ProviderBuilder::new()
        .on_http(d.deployment_network.rpc_url())
        .boxed();
    let builder = alloy_ccip_read::CCIPReader::builder()
        .with_provider(provider)
        .with_domain_id_provider(domain_id_provider)
        .with_gateway_client(GATEWAY_CLIENT.clone())
        // the first attempt is the plain eth_call
        .with_max_redirect_attempt(MAX_CCIP_LOOKUPS + 1);

    builder.build().expect("provider passed")
}
