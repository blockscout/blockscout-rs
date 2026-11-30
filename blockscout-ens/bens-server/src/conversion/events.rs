// SPDX-License-Identifier: LicenseRef-Blockscout

use super::{
    address_from_logic, order_direction_from_inner, page_size_from_inner, ConversionError,
};
use bens_logic::{
    entity::subgraph::domain_event::DomainEvent,
    hex,
    subgraph::{DomainEventCursor, DomainEventPaginationInput, EventSort, GetDomainHistoryInput},
};
use bens_proto::blockscout::bens::v1 as proto;

pub fn list_domain_events_from_inner(
    inner: proto::ListDomainEventsRequest,
) -> Result<GetDomainHistoryInput, ConversionError> {
    let sort = event_sort_from_inner(&inner.sort)?;
    let order = order_direction_from_inner(inner.order());
    let pagination = event_pagination_from_inner(inner.page_size, inner.page_token)?;
    Ok(GetDomainHistoryInput {
        network_id: Some(inner.chain_id),
        name: inner.name,
        sort,
        order,
        protocol_id: inner.protocol_id,
        pagination,
    })
}

pub fn event_pagination_from_inner(
    page_size: Option<u32>,
    page_token: Option<String>,
) -> Result<DomainEventPaginationInput, ConversionError> {
    let cursor = page_token
        .filter(|token| !token.is_empty())
        .map(|token| token.parse::<DomainEventCursor>())
        .transpose()
        .map_err(|e| ConversionError::UserRequest(e.to_string()))?;
    Ok(DomainEventPaginationInput {
        page_size: page_size_from_inner(page_size),
        cursor,
    })
}

pub fn event_from_logic(
    e: DomainEvent,
    chain_id: Option<i64>,
) -> Result<proto::DomainEvent, ConversionError> {
    let from_address = Some(address_from_logic(
        &e.from_address,
        chain_id,
        e.from_address_ens_domain_name,
    ));
    Ok(proto::DomainEvent {
        transaction_hash: hex(e.transaction_hash),
        timestamp: e.timestamp,
        from_address,
        action: e.method,
    })
}

pub fn event_sort_from_inner(inner: &str) -> Result<EventSort, ConversionError> {
    match inner {
        "" | "timestamp" => Ok(EventSort::BlockNumber),
        _ => Err(ConversionError::UserRequest(format!(
            "unknown sort field '{inner}'"
        ))),
    }
}
