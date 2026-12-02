// SPDX-License-Identifier: LicenseRef-Blockscout

use crate::{
    entity::subgraph::domain::{CreationAddr2Name, CreationDomain},
    protocols::{DomainName, DomainNameOnProtocol},
    subgraph::ResolverInSubgraph,
};
use alloy::primitives::Address;
use chrono::{DateTime, Utc};

#[derive(Debug, Clone)]
pub struct DomainInfoFromOffchainResolution {
    pub id: String,
    pub name: String,
    pub addr: Address,
    pub resolver_address: Address,
    pub stored_offchain: bool,
    pub resolved_with_wildcard: bool,
    pub expiry_date: Option<DateTime<Utc>>,
    pub addr_to_name: Option<String>,
}

/// Outcome of one offchain resolution of a name.
#[derive(Debug, Clone)]
pub enum OffchainResolution {
    /// The name resolves: save the answer.
    Resolved(Box<ResolveResult>),
    /// Confirmed negative: no resolver serves the name, or its resolver
    /// returns no address. An answer saved earlier is dropped.
    NotFound,
    /// Nothing is confirmed: the resolution failed (RPC, gateway or database
    /// error) or the protocol has none. An answer saved earlier stays.
    Unknown,
}

#[derive(Debug, Clone, Default)]
pub struct ResolveResult {
    pub domain: CreationDomain,
    pub maybe_reverse_record: Option<CreationAddr2Name>,
}

pub fn offchain_resolution_to_resolve_result(
    from_user: &DomainNameOnProtocol<'_>,
    ccip_read_info: DomainInfoFromOffchainResolution,
) -> ResolveResult {
    let parent = from_user.inner.iter_parents_with_self().nth(1);
    let resolver =
        ResolverInSubgraph::new(ccip_read_info.resolver_address, ccip_read_info.id.clone());
    let now = chrono::Utc::now();

    let resolved_address =
        non_zero_address(ccip_read_info.addr).map(|a| a.to_string().to_lowercase());
    let domain = CreationDomain {
        id: ccip_read_info.id.clone(),
        name: Some(ccip_read_info.name.clone()),
        label_name: Some(from_user.inner.label_name().to_string()),
        labelhash: Some(from_user.inner.labelhash().to_vec()),
        parent: parent.map(|p| p.id().to_string()),
        subdomain_count: 0,
        resolved_address,
        resolver: Some(resolver.to_string()),
        is_migrated: true,
        stored_offchain: ccip_read_info.stored_offchain,
        resolved_with_wildcard: ccip_read_info.resolved_with_wildcard,
        created_at: now.timestamp().into(),
        owner: Address::ZERO.to_string(),
        wrapped_owner: None,
        expiry_date: ccip_read_info.expiry_date.map(|d| d.timestamp().into()),
        is_expired: false,
    };

    let maybe_addr_to_name = ccip_read_info.addr_to_name.as_ref().and_then(|name| {
        let protocol_specific = from_user
            .deployed_protocol
            .protocol
            .info
            .protocol_specific
            .clone();
        DomainName::new_from_name_and_protocol(name, &protocol_specific).ok()
    });
    let maybe_reverse_record = match (&domain.resolved_address, maybe_addr_to_name) {
        (Some(addr), Some(name)) => Some(CreationAddr2Name {
            resolved_address: addr.clone(),
            domain_id: Some(name.id().to_string()),
            domain_name: Some(name.name().to_string()),
        }),
        (Some(addr), None) => Some(CreationAddr2Name {
            resolved_address: addr.clone(),
            domain_id: None,
            domain_name: None,
        }),
        (None, _) => None,
    };

    ResolveResult {
        domain,
        maybe_reverse_record,
    }
}

fn non_zero_address(addr: Address) -> Option<Address> {
    match addr {
        Address::ZERO => None,
        addr => Some(addr),
    }
}
