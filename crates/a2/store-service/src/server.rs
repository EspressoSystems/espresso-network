//! The store service: a [`Store`] served over gRPC.

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use bytes::{Bytes, BytesMut};
use espresso_types::NsTable;
use futures::{StreamExt, stream::BoxStream};
use hotshot_types::data::{BlockNumber, EpochNumber};
use store_api::{
    CheckpointMoved, FeeBalances, Item, Lookup, Missing, Order, Part, PayloadSource, RewardWrite,
    Store, encoding,
    proto::{
        self, get_payload_response::Data, save_payload_request::Event, store_server::StoreServer,
    },
    wire::{
        MAX_MESSAGE_SIZE, decode, decode_json, encode_json, limit_from, part_from, part_to,
        parts_from, place_to, range_from, range_to, rank_from,
    },
};
use tonic::{Request, Response, Status, Streaming};

/// The store service over `store`.
///
/// It answers what the store does not serve yet as unimplemented.
pub fn server(store: Arc<dyn Store>) -> StoreServer<impl proto::store_server::Store> {
    StoreServer::new(Service { store })
        .max_decoding_message_size(MAX_MESSAGE_SIZE)
        .max_encoding_message_size(MAX_MESSAGE_SIZE)
}

struct Service {
    store: Arc<dyn Store>,
}

type Answer<T> = Result<Response<T>, Status>;

#[tonic::async_trait]
impl proto::store_server::Store for Service {
    type ChangesStream = BoxStream<'static, Result<proto::ChangesResponse, Status>>;
    type GetPayloadStream = BoxStream<'static, Result<proto::GetPayloadResponse, Status>>;

    async fn changes(&self, _: Request<proto::ChangesRequest>) -> Answer<Self::ChangesStream> {
        let changes = self.store.changes().await.map_err(internal)?;
        let responses = changes.map(|()| Ok(proto::ChangesResponse {}));
        Ok(Response::new(responses.boxed()))
    }

    async fn get_bounds(
        &self,
        _: Request<proto::GetBoundsRequest>,
    ) -> Answer<proto::GetBoundsResponse> {
        let bounds = self.store.bounds().await.map_err(internal)?;
        Ok(Response::new(proto::GetBoundsResponse {
            floor: *bounds.floor,
            newest: bounds.newest.map(|newest| *newest),
        }))
    }

    async fn get_item(
        &self,
        request: Request<proto::GetItemRequest>,
    ) -> Answer<proto::GetItemResponse> {
        let height = BlockNumber::new(request.into_inner().height);
        let item = self.store.item(height).await.map_err(internal)?;
        Ok(Response::new(proto::GetItemResponse {
            item: item
                .as_ref()
                .map(encoding::encode)
                .transpose()
                .map_err(internal)?,
        }))
    }

    async fn get_items(
        &self,
        request: Request<proto::GetItemsRequest>,
    ) -> Answer<proto::GetItemsResponse> {
        let request = request.into_inner();
        let heights = BlockNumber::new(request.start)..BlockNumber::new(request.end);
        let items = self.store.items(heights).await.map_err(internal)?;
        Ok(Response::new(proto::GetItemsResponse {
            items: items
                .iter()
                .map(encoding::encode)
                .collect::<Result<_, _>>()
                .map_err(internal)?,
        }))
    }

    async fn get_vid_common(
        &self,
        request: Request<proto::GetVidCommonRequest>,
    ) -> Answer<proto::GetVidCommonResponse> {
        let height = BlockNumber::new(request.into_inner().height);
        let vid_common = self.store.vid_common(height).await.map_err(internal)?;
        Ok(Response::new(proto::GetVidCommonResponse {
            vid_common: vid_common
                .as_ref()
                .map(encoding::encode)
                .transpose()
                .map_err(internal)?,
        }))
    }

    async fn get_cert2(
        &self,
        request: Request<proto::GetCert2Request>,
    ) -> Answer<proto::GetCert2Response> {
        let height = BlockNumber::new(request.into_inner().height);
        let cert2 = self.store.cert2(height).await.map_err(internal)?;
        Ok(Response::new(proto::GetCert2Response {
            cert2: cert2
                .as_ref()
                .map(encoding::encode)
                .transpose()
                .map_err(internal)?,
        }))
    }

    async fn get_state_cert(
        &self,
        request: Request<proto::GetStateCertRequest>,
    ) -> Answer<proto::GetStateCertResponse> {
        let height = BlockNumber::new(request.into_inner().height);
        let state_cert = self.store.state_cert(height).await.map_err(internal)?;
        Ok(Response::new(proto::GetStateCertResponse {
            state_cert: state_cert
                .as_ref()
                .map(encoding::encode)
                .transpose()
                .map_err(internal)?,
        }))
    }

    async fn get_state(
        &self,
        request: Request<proto::GetStateRequest>,
    ) -> Answer<proto::GetStateResponse> {
        let height = BlockNumber::new(request.into_inner().height);
        let state = self.store.state(height).await.map_err(internal)?;
        Ok(Response::new(proto::GetStateResponse {
            state: state
                .as_ref()
                .map(encoding::encode)
                .transpose()
                .map_err(internal)?,
        }))
    }

    async fn get_record(
        &self,
        request: Request<proto::GetRecordRequest>,
    ) -> Answer<proto::GetRecordResponse> {
        let height = BlockNumber::new(request.into_inner().height);
        let Some(record) = self.store.record(height).await.map_err(internal)? else {
            return Ok(Response::new(proto::GetRecordResponse::default()));
        };
        Ok(Response::new(proto::GetRecordResponse {
            item: Some(record.item),
            parts: part_values(record.parts),
        }))
    }

    async fn get_records(
        &self,
        request: Request<proto::GetRecordsRequest>,
    ) -> Answer<proto::GetRecordsResponse> {
        let request = request.into_inner();
        let heights = BlockNumber::new(request.start)..BlockNumber::new(request.end);
        let records = self.store.records(heights).await.map_err(internal)?;
        let records = records.into_iter().map(|record| proto::Record {
            height: *record.height,
            item: record.item,
            parts: part_values(record.parts),
        });
        Ok(Response::new(proto::GetRecordsResponse {
            records: records.collect(),
        }))
    }

    async fn get_height(
        &self,
        request: Request<proto::GetHeightRequest>,
    ) -> Answer<proto::GetHeightResponse> {
        use proto::get_height_request::Lookup as Sent;
        let lookup = match request.into_inner().lookup {
            Some(Sent::BlockHash(hash)) => Lookup::BlockHash(decode(&hash).map_err(invalid)?),
            Some(Sent::Header(commitment)) => Lookup::Header(decode(&commitment).map_err(invalid)?),
            Some(Sent::Payload(commitment)) => {
                Lookup::Payload(decode(&commitment).map_err(invalid)?)
            },
            Some(Sent::BeforeUnixNanos(nanos)) => {
                Lookup::Before(SystemTime::UNIX_EPOCH + Duration::from_nanos(nanos))
            },
            Some(Sent::Cert2From(height)) => Lookup::Cert2From(BlockNumber::new(height)),
            None => return Err(Status::invalid_argument("no lookup")),
        };
        let height = self.store.height_of(&lookup).await.map_err(internal)?;
        Ok(Response::new(proto::GetHeightResponse {
            height: height.map(|height| *height),
        }))
    }

    async fn get_missing(
        &self,
        request: Request<proto::GetMissingRequest>,
    ) -> Answer<proto::GetMissingResponse> {
        let request = request.into_inner();
        let what = match request.part {
            None => Missing::Item,
            Some(part) => Missing::Part(part_from(part).map_err(invalid)?),
        };
        let within = request
            .within
            .ok_or_else(|| Status::invalid_argument("no range"))?;
        let within = range_from(within);
        let limit = limit_from(request.limit);
        let order = match request.newest_first {
            true => Order::NewestFirst,
            false => Order::OldestFirst,
        };
        let ranges = self.store.missing(what, within, limit, order);
        let ranges = ranges.await.map_err(internal)?;
        Ok(Response::new(proto::GetMissingResponse {
            ranges: ranges.iter().map(range_to).collect(),
        }))
    }

    async fn find_transaction(
        &self,
        request: Request<proto::FindTransactionRequest>,
    ) -> Answer<proto::FindTransactionResponse> {
        let hash = decode(&request.into_inner().hash).map_err(invalid)?;
        let found = self.store.find_transaction(&hash).await.map_err(internal)?;
        Ok(Response::new(proto::FindTransactionResponse {
            place: found.as_ref().map(place_to),
        }))
    }

    async fn get_transaction_at(
        &self,
        request: Request<proto::GetTransactionAtRequest>,
    ) -> Answer<proto::FindTransactionResponse> {
        let request = request.into_inner();
        let height = BlockNumber::new(request.height);
        let found = self.store.transaction_at(height, request.position);
        let found = found.await.map_err(internal)?;
        Ok(Response::new(proto::FindTransactionResponse {
            place: found.as_ref().map(place_to),
        }))
    }

    async fn get_transaction_places(
        &self,
        request: Request<proto::GetTransactionPlacesRequest>,
    ) -> Answer<proto::GetTransactionPlacesResponse> {
        let r = request.into_inner();
        let namespace = r.namespace.map(espresso_types::NamespaceId);
        let places = self.store.transaction_places(
            BlockNumber::new(r.height),
            namespace,
            r.from,
            limit_from(r.limit),
        );
        let places = places.await.map_err(internal)?;
        Ok(Response::new(proto::GetTransactionPlacesResponse {
            places: places.iter().map(place_to).collect(),
        }))
    }

    async fn get_transactions_before(
        &self,
        request: Request<proto::GetTransactionsBeforeRequest>,
    ) -> Answer<proto::GetTransactionPlacesResponse> {
        let r = request.into_inner();
        let at = r.at.map(rank_from);
        let namespace = r.namespace.map(espresso_types::NamespaceId);
        let places = self
            .store
            .transactions_before(at, namespace, limit_from(r.limit));
        let places = places.await.map_err(internal)?;
        Ok(Response::new(proto::GetTransactionPlacesResponse {
            places: places.iter().map(place_to).collect(),
        }))
    }

    async fn get_transactions_with_hash(
        &self,
        request: Request<proto::GetTransactionsWithHashRequest>,
    ) -> Answer<proto::GetTransactionPlacesResponse> {
        let r = request.into_inner();
        let hash = decode(&r.hash).map_err(invalid)?;
        let places = self
            .store
            .transactions_with_hash(&hash, limit_from(r.limit));
        let places = places.await.map_err(internal)?;
        Ok(Response::new(proto::GetTransactionPlacesResponse {
            places: places.iter().map(place_to).collect(),
        }))
    }

    async fn get_height_totals(
        &self,
        request: Request<proto::GetHeightTotalsRequest>,
    ) -> Answer<proto::GetHeightTotalsResponse> {
        let height = BlockNumber::new(request.into_inner().height);
        let totals = self.store.height_totals(height).await.map_err(internal)?;
        let Some(totals) = totals else {
            return Ok(Response::new(proto::GetHeightTotalsResponse::default()));
        };
        let namespaces = totals
            .namespaces
            .iter()
            .map(|(namespace, totals)| proto::NamespaceTotals {
                namespace: namespace.0,
                transactions: totals.transactions,
                bytes: totals.bytes,
            })
            .collect();
        Ok(Response::new(proto::GetHeightTotalsResponse {
            indexed: true,
            refused: totals.refused,
            namespaces,
        }))
    }

    async fn get_totals(
        &self,
        request: Request<proto::GetTotalsRequest>,
    ) -> Answer<proto::GetTotalsResponse> {
        let request = request.into_inner();
        let heights = BlockNumber::new(request.first)..=BlockNumber::new(request.last);
        let namespace = request.namespace.map(espresso_types::NamespaceId);
        let totals = self
            .store
            .totals(heights, namespace)
            .await
            .map_err(internal)?;
        Ok(Response::new(proto::GetTotalsResponse {
            transactions: totals.totals.transactions,
            bytes: totals.totals.bytes,
            refused: totals.refused,
        }))
    }

    async fn get_membership(
        &self,
        request: Request<proto::GetMembershipRequest>,
    ) -> Answer<proto::GetMembershipResponse> {
        let epoch = EpochNumber::new(request.into_inner().epoch);
        let membership = self.store.membership(epoch).await.map_err(internal)?;
        Ok(Response::new(proto::GetMembershipResponse {
            membership: encode_json(&membership).map_err(internal)?,
        }))
    }

    async fn get_memberships(
        &self,
        request: Request<proto::GetMembershipsRequest>,
    ) -> Answer<proto::GetMembershipsResponse> {
        let request = request.into_inner();
        let before = request.before.map(EpochNumber::new);
        let limit = limit_from(request.limit);
        let memberships = self.store.memberships(before, limit).await;
        let memberships = memberships.map_err(internal)?;
        Ok(Response::new(proto::GetMembershipsResponse {
            memberships: encode_json(&memberships).map_err(internal)?,
        }))
    }

    async fn get_stakes(
        &self,
        request: Request<proto::GetStakesRequest>,
    ) -> Answer<proto::GetStakesResponse> {
        let request = request.into_inner();
        let before = request.before.map(EpochNumber::new);
        let limit = limit_from(request.limit);
        let stakes = self.store.stakes(before, limit).await.map_err(internal)?;
        Ok(Response::new(proto::GetStakesResponse {
            stakes: encode_json(&stakes).map_err(internal)?,
        }))
    }

    async fn get_events(
        &self,
        request: Request<proto::GetEventsRequest>,
    ) -> Answer<proto::GetEventsResponse> {
        let request = request.into_inner();
        let from = (request.from_block, request.from_log_index);
        let limit = limit_from(request.limit);
        let events = self.store.events(from, request.to, limit).await;
        let events = events.map_err(internal)?;
        Ok(Response::new(proto::GetEventsResponse {
            events: encode_json(&events).map_err(internal)?,
        }))
    }

    async fn get_checkpoint(
        &self,
        _: Request<proto::GetCheckpointRequest>,
    ) -> Answer<proto::GetCheckpointResponse> {
        let checkpoint = self.store.checkpoint().await.map_err(internal)?;
        let checkpoint = checkpoint.as_ref().map(encode_json).transpose();
        Ok(Response::new(proto::GetCheckpointResponse {
            checkpoint: checkpoint.map_err(internal)?,
        }))
    }

    async fn get_drb_input(
        &self,
        request: Request<proto::GetDrbInputRequest>,
    ) -> Answer<proto::GetDrbInputResponse> {
        let input = self.store.drb_input(request.into_inner().epoch).await;
        let input = input.map_err(internal)?;
        Ok(Response::new(proto::GetDrbInputResponse {
            input: input
                .as_ref()
                .map(encoding::encode)
                .transpose()
                .map_err(internal)?,
        }))
    }

    async fn get_payload(
        &self,
        request: Request<proto::GetPayloadRequest>,
    ) -> Answer<Self::GetPayloadStream> {
        let request = request.into_inner();
        let commitment = decode(&request.commitment).map_err(invalid)?;
        let range = request.range.map(|range| range.start..range.end);
        let source = self.store.payload(&commitment, range).await;
        let responses = match source.map_err(internal)? {
            None => futures::stream::empty().boxed(),
            Some(PayloadSource::Url(url)) => {
                let response = proto::GetPayloadResponse {
                    data: Some(Data::Url(url.into())),
                };
                futures::stream::once(async { Ok(response) }).boxed()
            },
            Some(PayloadSource::Chunks(chunks)) => chunks
                .map(|chunk| {
                    Ok(proto::GetPayloadResponse {
                        data: Some(Data::Chunk(chunk.map_err(internal)?)),
                    })
                })
                .boxed(),
        };
        Ok(Response::new(responses))
    }

    async fn get_payload_status(
        &self,
        request: Request<proto::GetPayloadStatusRequest>,
    ) -> Answer<proto::GetPayloadStatusResponse> {
        let commitment = decode(&request.into_inner().commitment).map_err(invalid)?;
        let status = self.store.payload_status(&commitment).await;
        let status = status.map_err(internal)?;
        Ok(Response::new(proto::GetPayloadStatusResponse {
            held: status.held,
            stored: status.stored,
        }))
    }

    async fn get_stake_table(
        &self,
        request: Request<proto::GetStakeTableRequest>,
    ) -> Answer<proto::GetStakeTableResponse> {
        let epoch = EpochNumber::new(request.into_inner().epoch);
        let table = self.store.stake_table(epoch).await.map_err(internal)?;
        Ok(Response::new(proto::GetStakeTableResponse {
            table: table
                .as_ref()
                .map(encoding::encode)
                .transpose()
                .map_err(internal)?,
        }))
    }

    async fn get_service_records(
        &self,
        request: Request<proto::GetServiceRecordsRequest>,
    ) -> Answer<proto::GetServiceRecordsResponse> {
        let epoch = request.into_inner().epoch.map(EpochNumber::new);
        let records = self.store.service_records(epoch).await;
        let (epoch, records) = records.map_err(internal)?.unzip();
        Ok(Response::new(proto::GetServiceRecordsResponse {
            epoch: epoch.map(|epoch| *epoch),
            records: records.unwrap_or_default(),
        }))
    }

    async fn save_block(
        &self,
        request: Request<proto::SaveBlockRequest>,
    ) -> Answer<proto::SaveBlockResponse> {
        let request = request.into_inner();
        let item: Item = encoding::decode(&request.item).map_err(invalid)?;
        let parts = parts_from(request.parts).map_err(invalid)?;
        self.store
            .save_block(&item, &parts)
            .await
            .map_err(internal)?;
        Ok(Response::new(proto::SaveBlockResponse {}))
    }

    async fn save_parts(
        &self,
        request: Request<proto::SavePartsRequest>,
    ) -> Answer<proto::SavePartsResponse> {
        let request = request.into_inner();
        let parts = parts_from(request.parts).map_err(invalid)?;
        let height = BlockNumber::new(request.height);
        self.store
            .save_parts(height, &parts)
            .await
            .map_err(internal)?;
        Ok(Response::new(proto::SavePartsResponse {}))
    }

    async fn save_payload(
        &self,
        request: Request<Streaming<proto::SavePayloadRequest>>,
    ) -> Answer<proto::SavePayloadResponse> {
        let mut requests = request.into_inner();
        let Some(Event::Head(head)) = requests.message().await?.and_then(|request| request.event)
        else {
            return Err(Status::invalid_argument("a payload without a head"));
        };
        let commitment = decode(&head.commitment).map_err(invalid)?;
        let ns_table = NsTable::from_bytes_unchecked(&head.ns_table);
        let size = usize::try_from(head.size).map_err(|_| Status::invalid_argument("too large"))?;
        // The size is the client's word, so it is not trusted with the allocation.
        let mut payload = BytesMut::with_capacity(size.min(MAX_MESSAGE_SIZE));
        while let Some(request) = requests.message().await? {
            let chunk = match request.event {
                Some(Event::Chunk(chunk)) => chunk,
                Some(Event::Head(_)) => {
                    return Err(Status::invalid_argument("a payload head within a payload"));
                },
                None => return Err(Status::invalid_argument("a request without an event")),
            };
            if payload.len() + chunk.len() > size {
                return Err(Status::invalid_argument("a payload longer than announced"));
            }
            payload.extend_from_slice(&chunk);
        }
        if payload.len() != size {
            return Err(Status::invalid_argument("a payload shorter than announced"));
        }
        self.store
            .save_payload(&commitment, &ns_table, payload.freeze())
            .await
            .map_err(internal)?;
        Ok(Response::new(proto::SavePayloadResponse {}))
    }

    async fn save_membership(
        &self,
        request: Request<proto::SaveMembershipRequest>,
    ) -> Answer<proto::SaveMembershipResponse> {
        let request = request.into_inner();
        let update = decode_json(&request.update).map_err(invalid)?;
        let epoch = EpochNumber::new(request.epoch);
        self.store
            .save_membership(epoch, update)
            .await
            .map_err(internal)?;
        Ok(Response::new(proto::SaveMembershipResponse {}))
    }

    async fn save_events(
        &self,
        request: Request<proto::SaveEventsRequest>,
    ) -> Answer<proto::SaveEventsResponse> {
        let request = request.into_inner();
        let events = decode_json(&request.events).map_err(invalid)?;
        let saved = self.store.save_events(request.l1_finalized, events).await;
        saved.map_err(internal)?;
        Ok(Response::new(proto::SaveEventsResponse {}))
    }

    async fn save_drb_input(
        &self,
        request: Request<proto::SaveDrbInputRequest>,
    ) -> Answer<proto::SaveDrbInputResponse> {
        let input = encoding::decode(&request.into_inner().input).map_err(invalid)?;
        self.store.save_drb_input(input).await.map_err(internal)?;
        Ok(Response::new(proto::SaveDrbInputResponse {}))
    }

    async fn save_stake_table(
        &self,
        request: Request<proto::SaveStakeTableRequest>,
    ) -> Answer<proto::SaveStakeTableResponse> {
        let request = request.into_inner();
        let table: Vec<_> = encoding::decode(&request.table).map_err(invalid)?;
        let epoch = EpochNumber::new(request.epoch);
        self.store
            .save_stake_table(epoch, &table)
            .await
            .map_err(internal)?;
        Ok(Response::new(proto::SaveStakeTableResponse {}))
    }

    async fn save_checkpoint(
        &self,
        request: Request<proto::SaveCheckpointRequest>,
    ) -> Answer<proto::SaveCheckpointResponse> {
        let request = request.into_inner();
        let checkpoint = decode_json(&request.checkpoint).map_err(invalid)?;
        let expected = request.expected.map(EpochNumber::new);
        match self.store.save_checkpoint(expected, &checkpoint).await {
            Ok(()) => Ok(Response::new(proto::SaveCheckpointResponse {})),
            Err(err) if err.is::<CheckpointMoved>() => Err(Status::aborted(format!("{err:#}"))),
            Err(err) => Err(internal(err)),
        }
    }

    async fn forget_epochs_before(
        &self,
        request: Request<proto::ForgetEpochsBeforeRequest>,
    ) -> Answer<proto::ForgetEpochsBeforeResponse> {
        let epoch = EpochNumber::new(request.into_inner().epoch);
        let forgotten = self.store.forget_epochs_before(epoch).await;
        forgotten.map_err(internal)?;
        Ok(Response::new(proto::ForgetEpochsBeforeResponse {}))
    }

    async fn get_state_row(
        &self,
        request: Request<proto::GetStateRowRequest>,
    ) -> Answer<proto::GetStateRowResponse> {
        let height = BlockNumber::new(request.into_inner().height);
        let row = self.store.state_row(height).await.map_err(internal)?;
        Ok(Response::new(proto::GetStateRowResponse {
            row: row
                .as_ref()
                .map(encoding::encode)
                .transpose()
                .map_err(internal)?,
        }))
    }

    async fn get_newest_state_row(
        &self,
        _: Request<proto::GetNewestStateRowRequest>,
    ) -> Answer<proto::GetNewestStateRowResponse> {
        let newest = self.store.newest_state_row().await.map_err(internal)?;
        let (height, row) = match newest {
            Some((height, row)) => (
                Some(*height),
                Some(encoding::encode(&row).map_err(internal)?),
            ),
            None => (None, None),
        };
        Ok(Response::new(proto::GetNewestStateRowResponse {
            height,
            row,
        }))
    }

    async fn get_reward_balances(
        &self,
        request: Request<proto::GetRewardBalancesRequest>,
    ) -> Answer<proto::GetRewardBalancesResponse> {
        let height = BlockNumber::new(request.into_inner().height);
        let rewards = self.store.reward_balances(height).await.map_err(internal)?;
        Ok(Response::new(proto::GetRewardBalancesResponse {
            rewards: rewards
                .as_ref()
                .map(encoding::encode)
                .transpose()
                .map_err(internal)?,
        }))
    }

    async fn get_chain_config(
        &self,
        request: Request<proto::GetChainConfigRequest>,
    ) -> Answer<proto::GetChainConfigResponse> {
        let commitment = decode(&request.into_inner().commitment).map_err(invalid)?;
        let config = self
            .store
            .chain_config(commitment)
            .await
            .map_err(internal)?;
        Ok(Response::new(proto::GetChainConfigResponse {
            chain_config: config
                .as_ref()
                .map(encoding::encode)
                .transpose()
                .map_err(internal)?,
        }))
    }

    async fn get_fee_balances(
        &self,
        _: Request<proto::GetFeeBalancesRequest>,
    ) -> Answer<proto::GetFeeBalancesResponse> {
        let balances = self.store.fee_balances().await.map_err(internal)?;
        Ok(Response::new(proto::GetFeeBalancesResponse {
            balances: balances
                .as_ref()
                .map(encoding::encode)
                .transpose()
                .map_err(internal)?,
        }))
    }

    async fn save_state_row(
        &self,
        request: Request<proto::SaveStateRowRequest>,
    ) -> Answer<proto::SaveStateRowResponse> {
        let request = request.into_inner();
        let row = encoding::decode(&request.row).map_err(invalid)?;
        let rewards: Option<RewardWrite> = request
            .rewards
            .as_deref()
            .map(encoding::decode)
            .transpose()
            .map_err(invalid)?;
        self.store
            .save_state_row(BlockNumber::new(request.height), &row, rewards.as_ref())
            .await
            .map_err(internal)?;
        Ok(Response::new(proto::SaveStateRowResponse {}))
    }

    async fn save_chain_config(
        &self,
        request: Request<proto::SaveChainConfigRequest>,
    ) -> Answer<proto::SaveChainConfigResponse> {
        let config = encoding::decode(&request.into_inner().chain_config).map_err(invalid)?;
        self.store
            .save_chain_config(&config)
            .await
            .map_err(internal)?;
        Ok(Response::new(proto::SaveChainConfigResponse {}))
    }

    async fn save_fee_balances(
        &self,
        request: Request<proto::SaveFeeBalancesRequest>,
    ) -> Answer<proto::SaveFeeBalancesResponse> {
        let balances: FeeBalances =
            encoding::decode(&request.into_inner().balances).map_err(invalid)?;
        self.store
            .save_fee_balances(&balances)
            .await
            .map_err(internal)?;
        Ok(Response::new(proto::SaveFeeBalancesResponse {}))
    }

    async fn clear_stake_tables(
        &self,
        _: Request<proto::ClearStakeTablesRequest>,
    ) -> Answer<proto::ClearStakeTablesResponse> {
        Err(not_served("ClearStakeTables"))
    }

    async fn lease(&self, request: Request<proto::LeaseRequest>) -> Answer<proto::LeaseResponse> {
        let request = request.into_inner();
        let ttl = Duration::from_millis(request.ttl_ms);
        let held = self
            .store
            .lease(&request.name, &request.holder, ttl)
            .await
            .map_err(internal)?;
        Ok(Response::new(proto::LeaseResponse { held }))
    }

    async fn get_table_sizes(
        &self,
        _: Request<proto::GetTableSizesRequest>,
    ) -> Answer<proto::GetTableSizesResponse> {
        let tables = self.store.table_sizes().await.map_err(internal)?;
        let tables = tables
            .into_iter()
            .map(|table| proto::TableSize {
                name: table.name,
                rows: table.rows,
                bytes: table.bytes,
            })
            .collect();
        Ok(Response::new(proto::GetTableSizesResponse { tables }))
    }
}

fn not_served(rpc: &str) -> Status {
    Status::unimplemented(format!("this store service does not serve {rpc} yet"))
}

fn internal(err: anyhow::Error) -> Status {
    Status::internal(format!("{err:#}"))
}

fn invalid(err: anyhow::Error) -> Status {
    Status::invalid_argument(format!("{err:#}"))
}

/// `parts` as the service sends them.
fn part_values(parts: Vec<(Part, Bytes)>) -> Vec<proto::PartValue> {
    parts
        .into_iter()
        .map(|(part, value)| proto::PartValue {
            part: part_to(part).into(),
            value,
        })
        .collect()
}
