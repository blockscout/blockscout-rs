// SPDX-License-Identifier: LicenseRef-Blockscout

use super::{
    address_from_str_logic, and_not_zero_address, checksummed, maybe_protocol_filter_from_inner,
    protocol_from_logic, resolver_from_logic, ConversionError,
};
use crate::conversion::{map_convertion_error, order_direction_from_inner};
use alloy::primitives::Address;
use bens_logic::subgraph::{
    BatchResolveAddressNamesInput, DomainPaginationInput, DomainSortField, DomainToken,
    DomainTokenType, GetAddressInput, GetDomainInput, GetDomainOutput, LookupAddressInput,
    LookupDomainInput, LookupOutput,
};
use bens_proto::blockscout::bens::v1 as proto;
use nonempty::nonempty;
use std::{collections::BTreeMap, str::FromStr};

const DEFAULT_PAGE_SIZE: u32 = 50;

pub fn get_domain_input_from_inner(
    inner: proto::GetDomainRequest,
) -> Result<GetDomainInput, ConversionError> {
    let name = name_from_inner(inner.name)?;
    Ok(GetDomainInput {
        network_id: Some(inner.chain_id),
        name,
        only_active: inner.only_active,
        protocol_id: inner.protocol_id,
    })
}

pub fn lookup_domain_name_from_inner(
    inner: proto::LookupDomainNameRequest,
) -> Result<LookupDomainInput, ConversionError> {
    let pagination = pagination_from_proto_by_fields(
        &inner.sort,
        inner.order(),
        inner.page_size,
        inner.page_token,
    )?;
    let name = inner.name.map(name_from_inner).transpose()?;
    let maybe_filter_protocols = maybe_protocol_filter_from_inner(inner.protocols.clone());
    Ok(LookupDomainInput {
        network_id: Some(inner.chain_id),
        name,
        only_active: inner.only_active,
        pagination,
        protocols: maybe_filter_protocols,
        all_protocols: false,
    })
}

pub fn lookup_address_from_inner(
    inner: proto::LookupAddressRequest,
) -> Result<LookupAddressInput, ConversionError> {
    let pagination = pagination_from_proto_by_fields(
        &inner.sort,
        inner.order(),
        inner.page_size,
        inner.page_token,
    )?;
    let address = address_from_str_inner(&inner.address)?;
    let maybe_filter_protocols = maybe_protocol_filter_from_inner(inner.protocols);
    Ok(LookupAddressInput {
        network_id: Some(inner.chain_id),
        address,
        resolved_to: inner.resolved_to,
        owned_by: inner.owned_by,
        only_active: inner.only_active,
        pagination,
        protocols: maybe_filter_protocols,
        all_protocols: false,
    })
}

pub fn get_address_from_inner(
    inner: proto::GetAddressRequest,
) -> Result<GetAddressInput, ConversionError> {
    let address = address_from_str_inner(&inner.address)?;
    Ok(GetAddressInput {
        network_id: Some(inner.chain_id),
        address,
        protocols: inner.protocol_id.map(|p| nonempty![p]),
        all_protocols: false,
    })
}

pub fn domain_sort_from_inner(inner: &str) -> Result<DomainSortField, ConversionError> {
    match inner {
        "" | "registration_date" | "registrationDate" => Ok(DomainSortField::RegistrationDate),
        _ => Err(ConversionError::UserRequest(format!(
            "unknow sort field '{inner}'"
        ))),
    }
}

pub fn batch_resolve_from_inner(
    inner: proto::BatchResolveAddressNamesRequest,
) -> Result<BatchResolveAddressNamesInput, ConversionError> {
    let addresses = inner
        .addresses
        .iter()
        .map(|addr| address_from_str_inner(addr))
        .collect::<Result<_, _>>()?;
    Ok(BatchResolveAddressNamesInput {
        network_id: Some(inner.chain_id),
        addresses,
        protocols: None,
        all_protocols: false,
    })
}

pub fn batch_resolve_from_logic(
    output: BTreeMap<Address, String>,
    chain_id: Option<i64>,
) -> Result<proto::BatchResolveAddressNamesResponse, ConversionError> {
    let names = output
        .into_iter()
        .map(|(address, name)| {
            let address = checksummed(&address, chain_id);
            Ok((address, name))
        })
        .collect::<Result<_, _>>()?;
    Ok(proto::BatchResolveAddressNamesResponse { names })
}

pub fn detailed_domain_from_logic(
    output: GetDomainOutput,
    chain_id: Option<i64>,
) -> Result<proto::DetailedDomain, ConversionError> {
    let domain = output.domain;
    let protocol = output.protocol;
    let network = output.deployment_network;
    let owner =
        Some(address_from_str_logic(&domain.owner, chain_id)?).and_then(and_not_zero_address);
    let resolver_address = domain
        .resolver
        .map(|resolver| resolver_from_logic(resolver, chain_id))
        .transpose()?;
    let resolved_address = domain
        .resolved_address
        .map(|resolved_address| address_from_str_logic(&resolved_address, chain_id))
        .transpose()?;
    let wrapped_owner = domain
        .wrapped_owner
        .map(|wrapped_owner| address_from_str_logic(&wrapped_owner, chain_id))
        .transpose()?;
    let registrant = domain
        .registrant
        .map(|registrant| address_from_str_logic(&registrant, chain_id))
        .transpose()?;
    let tokens = output
        .tokens
        .into_iter()
        .map(|t| domain_token_from_logic(t, chain_id))
        .collect();
    let protocol_dapp_url = protocol
        .info
        .meta
        .render_protocol_dapp_url(domain.name.as_deref());
    let protocol_dapp_logo = protocol.info.meta.protocol_dapp_logo.clone();
    let protocol = Some(protocol_from_logic(protocol, network));
    Ok(proto::DetailedDomain {
        id: domain.id,
        name: domain.name.unwrap_or_default(),
        owner,
        resolved_address,
        registrant,
        wrapped_owner,
        expiry_date: domain.expiry_date.map(date_from_logic),
        registration_date: date_from_logic(domain.registration_date),
        other_addresses: domain.other_addresses.0.into_iter().collect(),
        tokens,
        protocol,
        stored_offchain: domain.stored_offchain,
        resolved_with_wildcard: domain.resolved_with_wildcard,
        resolver_address,
        protocol_dapp_url,
        protocol_dapp_logo,
    })
}

pub fn domain_from_logic(
    output: LookupOutput,
    chain_id: Option<i64>,
) -> Result<proto::Domain, ConversionError> {
    let domain = output.domain;
    let owner =
        Some(address_from_str_logic(&domain.owner, chain_id)?).and_then(and_not_zero_address);
    let resolved_address = domain
        .resolved_address
        .map(|resolved_address| address_from_str_logic(&resolved_address, chain_id))
        .transpose()?;
    let wrapped_owner = domain
        .wrapped_owner
        .map(|wrapped_owner| address_from_str_logic(&wrapped_owner, chain_id))
        .transpose()?;
    let protocol_dapp_url = output
        .protocol
        .info
        .meta
        .render_protocol_dapp_url(domain.name.as_deref());
    let protocol_dapp_logo = output.protocol.info.meta.protocol_dapp_logo.clone();
    let protocol = Some(protocol_from_logic(
        output.protocol,
        output.deployment_network,
    ));
    Ok(proto::Domain {
        id: domain.id,
        name: domain.name.unwrap_or_default(),
        owner,
        wrapped_owner,
        resolved_address,
        expiry_date: domain.expiry_date.map(date_from_logic),
        registration_date: date_from_logic(domain.registration_date),
        protocol,
        protocol_dapp_url,
        protocol_dapp_logo,
    })
}

pub fn pagination_from_logic(
    page_token: Option<String>,
    page_size: u32,
) -> Option<proto::Pagination> {
    page_token.map(|page_token| proto::Pagination {
        page_size,
        page_token,
    })
}

pub fn address_from_str_inner(addr: &str) -> Result<Address, ConversionError> {
    Address::from_str(addr)
        .map_err(|e| ConversionError::UserRequest(format!("invalid address '{addr}': {e}")))
}

fn name_from_inner(name: String) -> Result<String, ConversionError> {
    Ok(name)
}

pub(super) fn page_size_from_inner(page_size: Option<u32>) -> u32 {
    page_size.unwrap_or(DEFAULT_PAGE_SIZE).clamp(1, 100)
}

fn date_from_logic(d: chrono::DateTime<chrono::Utc>) -> String {
    d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn domain_token_from_logic(t: DomainToken, chain_id: Option<i64>) -> proto::Token {
    proto::Token {
        id: t.id,
        contract_hash: checksummed(&t.contract, chain_id),
        r#type: domain_token_type_from_logic(t._type).into(),
    }
}

fn domain_token_type_from_logic(t: DomainTokenType) -> proto::TokenType {
    match t {
        DomainTokenType::Native => proto::TokenType::NativeDomainToken,
        DomainTokenType::Wrapped => proto::TokenType::WrappedDomainToken,
    }
}

pub fn pagination_from_proto_by_fields(
    sort: &str,
    order: proto::Order,
    page_size: Option<u32>,
    page_token: Option<String>,
) -> Result<DomainPaginationInput, ConversionError> {
    Ok(DomainPaginationInput {
        sort: domain_sort_from_inner(sort)?,
        order: order_direction_from_inner(order),
        page_size: page_size_from_inner(page_size),
        page_token,
    })
}

pub fn from_resolved_domains_result(
    result: impl IntoIterator<Item = LookupOutput>,
    chain_id: Option<i64>,
) -> Result<Vec<proto::Domain>, tonic::Status> {
    result
        .into_iter()
        .map(|output| domain_from_logic(output, chain_id))
        .collect::<Result<_, _>>()
        .map_err(map_convertion_error)
}
