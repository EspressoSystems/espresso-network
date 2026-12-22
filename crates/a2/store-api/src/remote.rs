//! A client of a store service.

use std::{
    error::Error,
    future::Future,
    ops::{Range, RangeInclusive},
    pin::Pin,
    task::{self, Poll},
    time::{Duration, SystemTime},
};

use anyhow::{Context, anyhow, ensure};
use async_trait::async_trait;
use bytes::Bytes;
use committable::Commitment;
use espresso_types::{
    ChainConfig, NamespaceId, NsTable, SeqTypes, Transaction,
    traits::StakeTuple,
    v0_3::{EventKey, StakeTableEvent},
};
use futures::{
    Stream, StreamExt,
    stream::{self, BoxStream},
};
use hotshot_types::{
    PeerConfig,
    data::{BlockNumber, EpochNumber, VidCommitment, VidCommon},
    drb::DrbInput,
    simple_certificate::{Certificate2, LightClientStateUpdateCertificateV2},
    traits::EncodeBytes,
};
use membership::{Checkpoint, CheckpointMoved, EpochMembership, StakeEvents};
use rand::seq::SliceRandom;
use tokio::{sync::watch, task::JoinHandle};
use tonic::{
    ConnectError, Status, TimeoutExpired,
    transport::{Channel, ClientTlsConfig, Endpoint},
};
use url::Url;

use crate::{
    BlockState, Bounds, FeeBalances, HeightTotals, Item, Lookup, Missing, Order, Parts,
    PayloadSource, PayloadStatus, RangeTotals, Record, RewardWrite, StateRow, Store, StoredRewards,
    TableSize, Totals, TransactionPlace, TransactionRank, encoding,
    proto::{self, get_payload_response::Data, store_client::StoreClient},
    wire::{
        MAX_MESSAGE_SIZE, chunks, decode_json, encode, encode_json, limit_to, part_from, part_to,
        parts_to, place_from, range_from, range_to, rank_to,
    },
};

/// How often the client pings the store service.
///
/// A connection that died without closing then fails the requests and the change stream on it,
/// instead of leaving them waiting.
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(10);

/// How long the client waits for the answer to a ping.
///
/// It drops the connection then.
const KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(20);

/// How long the client waits to connect to a store service before it tries another.
///
/// Store services run in the client's data centre, where connecting takes far less.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(100);

/// How long the TLS handshake with a store service may take before the client tries another.
///
/// It follows the connection, which [`CONNECT_TIMEOUT`] does not cover.
const TLS_TIMEOUT: Duration = Duration::from_secs(1);

/// How long a store service may take to start answering a request.
///
/// It bounds a request a store service took but never answers, and the store service gives up on
/// it then too. A stream's answer starts at once, so it does not bound the stream; any other
/// answer starts once the store service has it whole.
const DEADLINE: Duration = Duration::from_secs(10);

/// The [`DEADLINE`] of a request that stores a payload, which the store service answers only once
/// the payload, of up to the largest block, is in its object store.
const PAYLOAD_DEADLINE: Duration = Duration::from_secs(60);

/// How many times a client repeats a request a store service did not take, unless set otherwise.
///
/// Each repeat goes to the next of the store services in a random order, which starts over once
/// every one was tried, so with a single URL, such as a load balancer's, every repeat goes there.
pub const DEFAULT_RETRIES: usize = 2;

/// Calls `method` of a store service with `request`, as [`RemoteStore::call`] does, which may
/// repeat the request as `repeat` says.
macro_rules! call {
    ($store:expr, $repeat:expr, $method:ident($request:expr)) => {
        $store.call($repeat, |mut client| {
            let mut request = tonic::Request::new($request.clone());
            request.set_timeout(DEADLINE);
            async move { client.$method(request).await }
        })
    };
}

/// A client of store services.
///
/// Clones share the connections.
#[derive(Clone, Debug)]
pub struct RemoteStore {
    stores: Vec<Service>,

    /// How many times a request a store service did not take is repeated; see
    /// [`DEFAULT_RETRIES`].
    retries: usize,
}

impl RemoteStore {
    /// A client of the store services at `urls`, which spreads its requests over them.
    ///
    /// Each is `http`, or `https` with a certificate the system trusts, such as a load balancer
    /// in front of several store services. The client connects to each on its first request,
    /// and again after its connection is lost, so the store services need not be up yet.
    pub fn connect(urls: &[Url]) -> anyhow::Result<Self> {
        ensure!(!urls.is_empty(), "no store service to connect to");
        let stores = urls
            .iter()
            .map(|url| {
                let mut endpoint = Endpoint::from_shared(url.to_string())?
                    .connect_timeout(CONNECT_TIMEOUT)
                    .http2_keep_alive_interval(KEEP_ALIVE_INTERVAL)
                    .keep_alive_timeout(KEEP_ALIVE_TIMEOUT)
                    .keep_alive_while_idle(true);
                if url.scheme() == "https" {
                    let tls = ClientTlsConfig::new()
                        .with_native_roots()
                        .timeout(TLS_TIMEOUT);
                    endpoint = endpoint.tls_config(tls)?;
                }
                let client = StoreClient::new(endpoint.connect_lazy())
                    .max_decoding_message_size(MAX_MESSAGE_SIZE)
                    .max_encoding_message_size(MAX_MESSAGE_SIZE);
                Ok(Service {
                    url: url.clone(),
                    client,
                })
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(Self {
            stores,
            retries: DEFAULT_RETRIES,
        })
    }

    /// This client, repeating a request a store service did not take `retries` times; see
    /// [`DEFAULT_RETRIES`].
    pub fn with_retries(self, retries: usize) -> Self {
        Self { retries, ..self }
    }

    /// The answer to `call` of the first store service that takes it, trying them in random
    /// order, the client's `retries` times after the first.
    ///
    /// The next is tried when one cannot be connected to, which never got the request, or, if
    /// `repeat` allows, when one does not answer by the request's deadline, such as [`DEADLINE`].
    async fn call<T, F, Fut>(&self, repeat: Repeat, call: F) -> Result<T, Status>
    where
        F: Fn(StoreClient<Channel>) -> Fut,
        Fut: Future<Output = Result<T, Status>>,
    {
        let mut order: Vec<&Service> = self.stores.iter().collect();
        order.shuffle(&mut rand::thread_rng());
        let attempts = 1 + self.retries;
        let mut failed = None;
        for store in order.iter().cycle().take(attempts) {
            match call(store.client.clone()).await {
                Err(status) if repeat.retries(&status) => {
                    tracing::warn!(
                        url = %store.url,
                        %status,
                        "a store service did not take a request",
                    );
                    failed = Some((store, status));
                },
                answer => return answer,
            }
        }
        let (last, status) = failed.expect("a client has a store service");
        // The code stays, which callers match on.
        Err(Status::new(
            status.code(),
            format!(
                "no store service took the request in {attempts} attempts; the last, {}: {}",
                last.url,
                status.message(),
            ),
        ))
    }
}

#[async_trait]
impl Store for RemoteStore {
    /// The stream reads the service's notifications as they come, and changes between two reads
    /// of it come as one element; see [`Changes`].
    async fn changes(&self) -> anyhow::Result<BoxStream<'static, ()>> {
        let request = proto::ChangesRequest {};
        let responses = call!(self, Repeat::Safe, changes(request))
            .await?
            .into_inner();
        Ok(Changes::new(responses).boxed())
    }

    async fn bounds(&self) -> anyhow::Result<Bounds> {
        let request = proto::GetBoundsRequest {};
        let response = call!(self, Repeat::Safe, get_bounds(request))
            .await?
            .into_inner();
        Ok(Bounds {
            floor: BlockNumber::new(response.floor),
            newest: response.newest.map(BlockNumber::new),
        })
    }

    async fn item(&self, height: BlockNumber) -> anyhow::Result<Option<Item>> {
        let request = proto::GetItemRequest { height: *height };
        let response = call!(self, Repeat::Safe, get_item(request))
            .await?
            .into_inner();
        encoding::decode_maybe(response.item).context("decoding an item")
    }

    async fn items(&self, heights: Range<BlockNumber>) -> anyhow::Result<Vec<Item>> {
        let request = proto::GetItemsRequest {
            start: *heights.start,
            end: *heights.end,
        };
        let response = call!(self, Repeat::Safe, get_items(request))
            .await?
            .into_inner();
        response
            .items
            .iter()
            .map(|item| encoding::decode(item).context("decoding an item"))
            .collect()
    }

    async fn vid_common(&self, height: BlockNumber) -> anyhow::Result<Option<VidCommon>> {
        let request = proto::GetVidCommonRequest { height: *height };
        let response = call!(self, Repeat::Safe, get_vid_common(request))
            .await?
            .into_inner();
        encoding::decode_maybe(response.vid_common).context("decoding VID common data")
    }

    async fn cert2(&self, height: BlockNumber) -> anyhow::Result<Option<Certificate2<SeqTypes>>> {
        let request = proto::GetCert2Request { height: *height };
        let response = call!(self, Repeat::Safe, get_cert2(request))
            .await?
            .into_inner();
        encoding::decode_maybe(response.cert2).context("decoding a Certificate2")
    }

    async fn state_cert(
        &self,
        height: BlockNumber,
    ) -> anyhow::Result<Option<LightClientStateUpdateCertificateV2<SeqTypes>>> {
        let request = proto::GetStateCertRequest { height: *height };
        let response = call!(self, Repeat::Safe, get_state_cert(request))
            .await?
            .into_inner();
        encoding::decode_maybe(response.state_cert).context("decoding a state certificate")
    }

    async fn state(&self, height: BlockNumber) -> anyhow::Result<Option<BlockState>> {
        let request = proto::GetStateRequest { height: *height };
        let response = call!(self, Repeat::Safe, get_state(request))
            .await?
            .into_inner();
        encoding::decode_maybe(response.state).context("decoding a state")
    }

    async fn record(&self, height: BlockNumber) -> anyhow::Result<Option<Record>> {
        let request = proto::GetRecordRequest { height: *height };
        let response = call!(self, Repeat::Safe, get_record(request))
            .await?
            .into_inner();
        let Some(item) = response.item else {
            return Ok(None);
        };
        Ok(Some(record_from(height, item, response.parts)?))
    }

    async fn records(&self, heights: Range<BlockNumber>) -> anyhow::Result<Vec<Record>> {
        let request = proto::GetRecordsRequest {
            start: *heights.start,
            end: *heights.end,
        };
        let response = call!(self, Repeat::Safe, get_records(request))
            .await?
            .into_inner();
        response
            .records
            .into_iter()
            .map(|record| record_from(BlockNumber::new(record.height), record.item, record.parts))
            .collect()
    }

    async fn height_of(&self, lookup: &Lookup) -> anyhow::Result<Option<BlockNumber>> {
        use proto::get_height_request::Lookup as Sent;
        let sent = match lookup {
            Lookup::BlockHash(hash) => Sent::BlockHash(encode(hash)?),
            Lookup::Header(commitment) => Sent::Header(encode(commitment)?),
            Lookup::Payload(commitment) => Sent::Payload(encode(commitment)?),
            Lookup::Before(time) => {
                let since = time.duration_since(SystemTime::UNIX_EPOCH);
                let nanos = since.unwrap_or_default().as_nanos();
                Sent::BeforeUnixNanos(u64::try_from(nanos).unwrap_or(u64::MAX))
            },
            Lookup::Cert2From(height) => Sent::Cert2From(**height),
        };
        let request = proto::GetHeightRequest { lookup: Some(sent) };
        let response = call!(self, Repeat::Safe, get_height(request))
            .await?
            .into_inner();
        Ok(response.height.map(BlockNumber::new))
    }

    async fn missing(
        &self,
        what: Missing,
        within: Range<BlockNumber>,
        limit: usize,
        order: Order,
    ) -> anyhow::Result<Vec<Range<BlockNumber>>> {
        let request = proto::GetMissingRequest {
            part: match what {
                Missing::Item => None,
                Missing::Part(part) => Some(part_to(part).into()),
            },
            within: Some(range_to(&within)),
            limit: limit_to(limit),
            newest_first: order == Order::NewestFirst,
        };
        let response = call!(self, Repeat::Safe, get_missing(request))
            .await?
            .into_inner();
        Ok(response.ranges.into_iter().map(range_from).collect())
    }

    async fn find_transaction(
        &self,
        hash: &Commitment<Transaction>,
    ) -> anyhow::Result<Option<TransactionPlace>> {
        let request = proto::FindTransactionRequest {
            hash: encode(hash)?,
        };
        let response = call!(self, Repeat::Safe, find_transaction(request))
            .await?
            .into_inner();
        response.place.map(place_from).transpose()
    }

    async fn transaction_at(
        &self,
        height: BlockNumber,
        position: u64,
    ) -> anyhow::Result<Option<TransactionPlace>> {
        let request = proto::GetTransactionAtRequest {
            height: *height,
            position,
        };
        let response = call!(self, Repeat::Safe, get_transaction_at(request))
            .await?
            .into_inner();
        response.place.map(place_from).transpose()
    }

    async fn transaction_places(
        &self,
        height: BlockNumber,
        namespace: Option<NamespaceId>,
        from: u64,
        limit: usize,
    ) -> anyhow::Result<Vec<TransactionPlace>> {
        let request = proto::GetTransactionPlacesRequest {
            height: *height,
            namespace: namespace.map(|namespace| namespace.0),
            from,
            limit: limit_to(limit),
        };
        let response = call!(self, Repeat::Safe, get_transaction_places(request)).await?;
        let places = response.into_inner().places.into_iter().map(place_from);
        places.collect()
    }

    async fn transactions_before(
        &self,
        at: Option<TransactionRank>,
        namespace: Option<NamespaceId>,
        limit: usize,
    ) -> anyhow::Result<Vec<TransactionPlace>> {
        let request = proto::GetTransactionsBeforeRequest {
            at: at.as_ref().map(rank_to),
            namespace: namespace.map(|namespace| namespace.0),
            limit: limit_to(limit),
        };
        let response = call!(self, Repeat::Safe, get_transactions_before(request)).await?;
        let places = response.into_inner().places.into_iter().map(place_from);
        places.collect()
    }

    async fn transactions_with_hash(
        &self,
        hash: &Commitment<Transaction>,
        limit: usize,
    ) -> anyhow::Result<Vec<TransactionPlace>> {
        let request = proto::GetTransactionsWithHashRequest {
            hash: encode(hash)?,
            limit: limit_to(limit),
        };
        let response = call!(self, Repeat::Safe, get_transactions_with_hash(request)).await?;
        let places = response.into_inner().places.into_iter().map(place_from);
        places.collect()
    }

    async fn height_totals(&self, height: BlockNumber) -> anyhow::Result<Option<HeightTotals>> {
        let request = proto::GetHeightTotalsRequest { height: *height };
        let response = call!(self, Repeat::Safe, get_height_totals(request))
            .await?
            .into_inner();
        if !response.indexed {
            return Ok(None);
        }
        let namespaces = response
            .namespaces
            .into_iter()
            .map(|totals| {
                let counts = Totals {
                    transactions: totals.transactions,
                    bytes: totals.bytes,
                };
                (NamespaceId(totals.namespace), counts)
            })
            .collect();
        Ok(Some(HeightTotals {
            namespaces,
            refused: response.refused,
        }))
    }

    async fn totals(
        &self,
        heights: RangeInclusive<BlockNumber>,
        namespace: Option<NamespaceId>,
    ) -> anyhow::Result<RangeTotals> {
        let request = proto::GetTotalsRequest {
            first: **heights.start(),
            last: **heights.end(),
            namespace: namespace.map(|namespace| namespace.0),
        };
        let response = call!(self, Repeat::Safe, get_totals(request))
            .await?
            .into_inner();
        Ok(RangeTotals {
            totals: Totals {
                transactions: response.transactions,
                bytes: response.bytes,
            },
            refused: response.refused,
        })
    }

    async fn membership(&self, epoch: EpochNumber) -> anyhow::Result<EpochMembership> {
        let request = proto::GetMembershipRequest { epoch: *epoch };
        let response = call!(self, Repeat::Safe, get_membership(request))
            .await?
            .into_inner();
        decode_json(&response.membership).context("decoding a membership")
    }

    async fn memberships(
        &self,
        before: Option<EpochNumber>,
        limit: usize,
    ) -> anyhow::Result<Vec<(EpochNumber, EpochMembership)>> {
        let request = proto::GetMembershipsRequest {
            before: before.map(|epoch| *epoch),
            limit: limit_to(limit),
        };
        let response = call!(self, Repeat::Safe, get_memberships(request))
            .await?
            .into_inner();
        decode_json(&response.memberships).context("decoding memberships")
    }

    async fn stakes(
        &self,
        before: Option<EpochNumber>,
        limit: usize,
    ) -> anyhow::Result<Vec<(EpochNumber, StakeTuple)>> {
        let request = proto::GetStakesRequest {
            before: before.map(|epoch| *epoch),
            limit: limit_to(limit),
        };
        let response = call!(self, Repeat::Safe, get_stakes(request))
            .await?
            .into_inner();
        decode_json(&response.stakes).context("decoding stake tables")
    }

    async fn events(&self, from: EventKey, to: u64, limit: usize) -> anyhow::Result<StakeEvents> {
        let request = proto::GetEventsRequest {
            from_block: from.0,
            from_log_index: from.1,
            to,
            limit: limit_to(limit),
        };
        let response = call!(self, Repeat::Safe, get_events(request))
            .await?
            .into_inner();
        decode_json(&response.events).context("decoding stake-table events")
    }

    async fn checkpoint(&self) -> anyhow::Result<Option<Checkpoint>> {
        let request = proto::GetCheckpointRequest {};
        let response = call!(self, Repeat::Safe, get_checkpoint(request))
            .await?
            .into_inner();
        let checkpoint = response
            .checkpoint
            .map(|json| decode_json(&json))
            .transpose();
        checkpoint.context("decoding the checkpoint")
    }

    async fn drb_input(&self, epoch: u64) -> anyhow::Result<Option<DrbInput>> {
        let request = proto::GetDrbInputRequest { epoch };
        let response = call!(self, Repeat::Safe, get_drb_input(request))
            .await?
            .into_inner();
        encoding::decode_maybe(response.input).context("decoding DRB progress")
    }

    async fn payload(
        &self,
        commitment: &VidCommitment,
        range: Option<Range<u64>>,
    ) -> anyhow::Result<Option<PayloadSource>> {
        let request = proto::GetPayloadRequest {
            commitment: encode(commitment)?,
            range: range.map(|range| proto::ByteRange {
                start: range.start,
                end: range.end,
            }),
        };
        let mut responses = call!(self, Repeat::Safe, get_payload(request))
            .await?
            .into_inner();
        let first = match responses.message().await? {
            None => return Ok(None),
            Some(proto::GetPayloadResponse { data: Some(data) }) => data,
            Some(_) => anyhow::bail!("a payload response without data"),
        };
        let first = match first {
            Data::Url(url) => {
                let url = Url::parse(&url).context("parsing a payload URL")?;
                return Ok(Some(PayloadSource::Url(url)));
            },
            Data::Chunk(chunk) => chunk,
        };
        let rest = responses.map(|response| match response?.data {
            Some(Data::Chunk(chunk)) => Ok(chunk),
            Some(Data::Url(_)) => Err(anyhow!("a payload URL after its bytes")),
            None => Err(anyhow!("a payload response without data")),
        });
        let chunks = stream::once(async { Ok(first) }).chain(rest);
        Ok(Some(PayloadSource::Chunks(chunks.boxed())))
    }

    async fn payload_status(&self, commitment: &VidCommitment) -> anyhow::Result<PayloadStatus> {
        let request = proto::GetPayloadStatusRequest {
            commitment: encode(commitment)?,
        };
        let response = call!(self, Repeat::Safe, get_payload_status(request))
            .await?
            .into_inner();
        Ok(PayloadStatus {
            held: response.held,
            stored: response.stored,
        })
    }

    async fn stake_table(
        &self,
        epoch: EpochNumber,
    ) -> anyhow::Result<Option<Vec<PeerConfig<SeqTypes>>>> {
        let request = proto::GetStakeTableRequest { epoch: *epoch };
        let response = call!(self, Repeat::Safe, get_stake_table(request))
            .await?
            .into_inner();
        encoding::decode_maybe(response.table).context("decoding a stake table")
    }

    async fn service_records(
        &self,
        epoch: Option<EpochNumber>,
    ) -> anyhow::Result<Option<(EpochNumber, Vec<Bytes>)>> {
        let request = proto::GetServiceRecordsRequest {
            epoch: epoch.map(|epoch| *epoch),
        };
        let response = call!(self, Repeat::Safe, get_service_records(request)).await?;
        let response = response.into_inner();
        Ok(response
            .epoch
            .map(|epoch| (EpochNumber::new(epoch), response.records)))
    }

    async fn state_row(&self, height: BlockNumber) -> anyhow::Result<Option<StateRow>> {
        let request = proto::GetStateRowRequest { height: *height };
        let response = call!(self, Repeat::Safe, get_state_row(request))
            .await?
            .into_inner();
        encoding::decode_maybe(response.row).context("decoding a state row")
    }

    async fn newest_state_row(&self) -> anyhow::Result<Option<(BlockNumber, StateRow)>> {
        let request = proto::GetNewestStateRowRequest {};
        let response = call!(self, Repeat::Safe, get_newest_state_row(request)).await?;
        let response = response.into_inner();
        let row = encoding::decode_maybe(response.row).context("decoding a state row")?;
        Ok(response
            .height
            .zip(row)
            .map(|(height, row)| (BlockNumber::new(height), row)))
    }

    async fn reward_balances(&self, height: BlockNumber) -> anyhow::Result<Option<StoredRewards>> {
        let request = proto::GetRewardBalancesRequest { height: *height };
        let response = call!(self, Repeat::Safe, get_reward_balances(request)).await?;
        encoding::decode_maybe(response.into_inner().rewards).context("decoding reward balances")
    }

    async fn chain_config(
        &self,
        commitment: Commitment<ChainConfig>,
    ) -> anyhow::Result<Option<ChainConfig>> {
        let request = proto::GetChainConfigRequest {
            commitment: encode(&commitment)?,
        };
        let response = call!(self, Repeat::Safe, get_chain_config(request)).await?;
        encoding::decode_maybe(response.into_inner().chain_config)
            .context("decoding a chain config")
    }

    async fn fee_balances(&self) -> anyhow::Result<Option<FeeBalances>> {
        let request = proto::GetFeeBalancesRequest {};
        let response = call!(self, Repeat::Safe, get_fee_balances(request)).await?;
        encoding::decode_maybe(response.into_inner().balances).context("decoding fee balances")
    }

    async fn save_state_row(
        &self,
        height: BlockNumber,
        row: &StateRow,
        rewards: Option<&RewardWrite>,
    ) -> anyhow::Result<()> {
        let request = proto::SaveStateRowRequest {
            height: *height,
            row: encoding::encode(row)?,
            rewards: rewards.map(encoding::encode).transpose()?,
        };
        call!(self, Repeat::Safe, save_state_row(request)).await?;
        Ok(())
    }

    async fn save_chain_config(&self, config: &ChainConfig) -> anyhow::Result<()> {
        let request = proto::SaveChainConfigRequest {
            chain_config: encoding::encode(config)?,
        };
        call!(self, Repeat::Safe, save_chain_config(request)).await?;
        Ok(())
    }

    async fn save_fee_balances(&self, balances: &FeeBalances) -> anyhow::Result<()> {
        let request = proto::SaveFeeBalancesRequest {
            balances: encoding::encode(balances)?,
        };
        call!(self, Repeat::Safe, save_fee_balances(request)).await?;
        Ok(())
    }

    async fn save_block(&self, item: &Item, parts: &Parts) -> anyhow::Result<()> {
        let mut proposal = item.proposal.clone();
        proposal.unfill_block_payload();
        let item = Item {
            proposal,
            cert1: item.cert1.clone(),
        };
        let request = proto::SaveBlockRequest {
            item: encoding::encode(&item)?,
            parts: Some(parts_to(parts)?),
        };
        call!(self, Repeat::Safe, save_block(request)).await?;
        Ok(())
    }

    async fn save_parts(&self, height: BlockNumber, parts: &Parts) -> anyhow::Result<()> {
        let request = proto::SavePartsRequest {
            height: *height,
            parts: Some(parts_to(parts)?),
        };
        call!(self, Repeat::Safe, save_parts(request)).await?;
        Ok(())
    }

    async fn save_payload(
        &self,
        commitment: &VidCommitment,
        ns_table: &NsTable,
        payload: Bytes,
    ) -> anyhow::Result<()> {
        use proto::save_payload_request::Event;
        let head = proto::SavePayloadHead {
            commitment: encode(commitment)?,
            ns_table: Bytes::copy_from_slice(&ns_table.encode()),
            size: payload.len() as u64,
        };
        // A stream per store service tried; the chunks share the payload's bytes.
        self.call(Repeat::Safe, |mut client| {
            let events = std::iter::once(Event::Head(head.clone()))
                .chain(chunks(payload.clone()).map(Event::Chunk));
            let requests = events.map(|event| proto::SavePayloadRequest { event: Some(event) });
            let mut request = tonic::Request::new(stream::iter(requests));
            request.set_timeout(PAYLOAD_DEADLINE);
            async move { client.save_payload(request).await }
        })
        .await?;
        Ok(())
    }

    async fn save_membership(
        &self,
        epoch: EpochNumber,
        update: EpochMembership,
    ) -> anyhow::Result<()> {
        let request = proto::SaveMembershipRequest {
            epoch: *epoch,
            update: encode_json(&update)?,
        };
        call!(self, Repeat::Safe, save_membership(request)).await?;
        Ok(())
    }

    async fn save_events(
        &self,
        l1_finalized: u64,
        events: Vec<(EventKey, StakeTableEvent)>,
    ) -> anyhow::Result<()> {
        let request = proto::SaveEventsRequest {
            l1_finalized,
            events: encode_json(&events)?,
        };
        call!(self, Repeat::Safe, save_events(request)).await?;
        Ok(())
    }

    async fn save_drb_input(&self, input: DrbInput) -> anyhow::Result<()> {
        let request = proto::SaveDrbInputRequest {
            input: encoding::encode(&input)?,
        };
        call!(self, Repeat::Never, save_drb_input(request)).await?;
        Ok(())
    }

    async fn save_stake_table(
        &self,
        epoch: EpochNumber,
        table: &[PeerConfig<SeqTypes>],
    ) -> anyhow::Result<()> {
        let request = proto::SaveStakeTableRequest {
            epoch: *epoch,
            table: encoding::encode(&table.to_vec())?,
        };
        call!(self, Repeat::Safe, save_stake_table(request)).await?;
        Ok(())
    }

    async fn save_checkpoint(
        &self,
        expected: Option<EpochNumber>,
        checkpoint: &Checkpoint,
    ) -> anyhow::Result<()> {
        let request = proto::SaveCheckpointRequest {
            expected: expected.map(|epoch| *epoch),
            checkpoint: encode_json(checkpoint)?,
        };
        match call!(self, Repeat::Never, save_checkpoint(request)).await {
            Ok(_) => Ok(()),
            Err(status) if status.code() == tonic::Code::Aborted => {
                Err(CheckpointMoved { expected }.into())
            },
            Err(status) => Err(status.into()),
        }
    }

    async fn forget_epochs_before(&self, epoch: EpochNumber) -> anyhow::Result<()> {
        let request = proto::ForgetEpochsBeforeRequest { epoch: *epoch };
        call!(self, Repeat::Safe, forget_epochs_before(request)).await?;
        Ok(())
    }

    async fn lease(&self, name: &str, holder: &str, ttl: Duration) -> anyhow::Result<bool> {
        let request = proto::LeaseRequest {
            name: name.to_string(),
            holder: holder.to_string(),
            ttl_ms: u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX),
        };
        Ok(call!(self, Repeat::Safe, lease(request))
            .await?
            .into_inner()
            .held)
    }

    async fn table_sizes(&self) -> anyhow::Result<Vec<TableSize>> {
        let request = proto::GetTableSizesRequest {};
        let response = call!(self, Repeat::Safe, get_table_sizes(request)).await?;
        let tables = response.into_inner().tables.into_iter();
        Ok(tables
            .map(|table| TableSize {
                name: table.name,
                rows: table.rows,
                bytes: table.bytes,
            })
            .collect())
    }
}

/// The record of `height` from its item and parts as the service sends them.
fn record_from(
    height: BlockNumber,
    item: Bytes,
    parts: Vec<proto::PartValue>,
) -> anyhow::Result<Record> {
    let parts = parts
        .into_iter()
        .map(|part| {
            Ok((
                part_from(part.part).context("decoding a record")?,
                part.value,
            ))
        })
        .collect::<anyhow::Result<_>>()?;
    Ok(Record {
        height,
        item,
        parts,
    })
}

/// A store service of a client.
#[derive(Clone, Debug)]
struct Service {
    url: Url,
    client: StoreClient<Channel>,
}

/// Whether a request may go to another store service after one took it but did not answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Repeat {
    /// Repeating it does what it did once.
    Safe,

    /// A repeat may fail where the first succeeded: only one that never reached a store service
    /// goes to another.
    Never,
}

impl Repeat {
    /// Whether a request that failed with `status` goes to another store service.
    fn retries(self, status: &Status) -> bool {
        caused_by::<ConnectError>(status)
            || (self == Self::Safe && caused_by::<TimeoutExpired>(status))
    }
}

/// Whether `status` came of an error of type `E`.
fn caused_by<E: Error + 'static>(status: &Status) -> bool {
    let mut cause: Option<&(dyn Error + 'static)> = Some(status);
    while let Some(err) = cause {
        if err.is::<E>() {
            return true;
        }
        cause = err.source();
    }
    false
}

/// The store's changes, read from the service's notifications as they come.
///
/// A reader takes the next element only once it has read what it follows, and all readers of a
/// [`RemoteStore`] share its connection. Notifications left unread would pile up in it, and HTTP/2
/// answers many small unread frames by closing the connection. So a task owned by the stream
/// reads them at once, and the stream yields one element for all those since its last.
///
/// The stream ends when the task does: when the service ends its notifications, or they fail.
/// Dropping the stream stops the task.
struct Changes {
    changes: BoxStream<'static, ()>,
    task: JoinHandle<()>,
}

impl Changes {
    fn new(mut responses: tonic::Streaming<proto::ChangesResponse>) -> Self {
        let (changed, change) = watch::channel(());
        let task = tokio::spawn(async move {
            while let Some(response) = responses.next().await {
                if let Err(status) = response {
                    tracing::warn!("following the store's changes: {status}");
                    return;
                }
                changed.send_replace(());
            }
        });
        // A finished task drops the sender, which ends the stream, also when the task panicked.
        let changes = stream::unfold(change, |mut change| async move {
            change.changed().await.ok()?;
            Some(((), change))
        });
        Self {
            changes: changes.boxed(),
            task,
        }
    }
}

impl Stream for Changes {
    type Item = ();

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Option<()>> {
        self.changes.poll_next_unpin(cx)
    }
}

impl Drop for Changes {
    fn drop(&mut self) {
        self.task.abort();
    }
}
