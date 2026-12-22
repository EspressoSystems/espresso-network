//! The node service: what the store knows of the chain and of the validators.
//!
//! Everything here is answered from the store, its transaction counts and payload sizes from the
//! payload index the store keeps. What only a consensus node knows, such as its VID shares or
//! how often validators took part, is not served.

use std::ops::Range;

use consensus_api::discovery::SignedServiceRecord;
use espresso_api::{
    error::to_status,
    proto::{self, node_service_server::NodeService},
    v1::node::StakeTableWithEpochNumber,
};
use espresso_types::{Header, SeqTypes, v0_3::RegisteredValidator};
use hotshot_query_service_types::node::{
    Limits, ResourceSyncStatus, SyncStatus, SyncStatusQueryData, SyncStatusRange,
    TimeWindowQueryData,
};
use hotshot_types::{
    data::{BlockNumber, EpochNumber},
    signature_key::BLSPubKey,
    traits::block_contents::BlockHeader,
    utils::epoch_from_block_number,
};
use store_api::{EpochMembership, Missing, Order, Part, Totals};
use tonic::{Request, Response, Status};
use url::Url;

use crate::{
    ApiService,
    reader::Wait,
    request::{self, BlockKey, parse, required},
};

/// The most headers a header window holds, as in main's query service.
pub(crate) const WINDOW_LIMIT: usize = 500;

/// The most validators a page of all registered validators holds, as in main's API.
pub(crate) const VALIDATORS_LIMIT: u64 = 1000;

/// How many gaps, or heights missing a part, one question to the store returns.
const GAP_PAGE: usize = 1000;

#[tonic::async_trait]
impl NodeService for ApiService {
    async fn get_node_block_height(
        &self,
        _: Request<proto::GetNodeBlockHeightRequest>,
    ) -> Result<Response<proto::NodeBlockHeightResponse>, Status> {
        let newest = self.reader.newest().await?;
        Ok(Response::new(proto::NodeBlockHeightResponse {
            height: newest.map_or(0, |h| h + 1),
        }))
    }

    async fn get_transaction_count(
        &self,
        request: Request<proto::GetTransactionCountRequest>,
    ) -> Result<Response<proto::TransactionCountResponse>, Status> {
        let r = request.into_inner();
        let totals = self.totals(r.from, r.to, r.namespace).await?;
        Ok(Response::new(proto::TransactionCountResponse {
            count: totals.transactions,
        }))
    }

    async fn get_payload_size(
        &self,
        request: Request<proto::GetPayloadSizeRequest>,
    ) -> Result<Response<proto::PayloadSizeResponse>, Status> {
        let r = request.into_inner();
        let totals = self.totals(r.from, r.to, r.namespace).await?;
        Ok(Response::new(proto::PayloadSizeResponse {
            size: totals.bytes,
        }))
    }

    /// See [`ApiService::sync_status`].
    async fn get_sync_status(
        &self,
        _: Request<proto::GetSyncStatusRequest>,
    ) -> Result<Response<proto::SyncStatusResponse>, Status> {
        Ok(Response::new(self.sync_status().await?.into()))
    }

    /// The block reward of an epoch the store keeps the validators of. The reward used before
    /// rewards depended on the epoch is not stored, so asking without an epoch has no amount.
    async fn get_block_reward(
        &self,
        request: Request<proto::GetBlockRewardRequest>,
    ) -> Result<Response<proto::BlockRewardResponse>, Status> {
        let amount = match request.into_inner().epoch {
            Some(epoch) => self
                .membership(EpochNumber::new(epoch))
                .await?
                .stake
                .and_then(|(_, reward, ..)| reward),
            None => None,
        };
        Ok(Response::new(proto::BlockRewardResponse {
            amount: amount.map(|amount| amount.to_string()),
        }))
    }

    async fn get_header_window(
        &self,
        request: Request<proto::GetHeaderWindowRequest>,
    ) -> Result<Response<proto::HeaderWindowResponse>, Status> {
        let r = request.into_inner();
        let end = required(r.end, "end")?;
        let window = match (r.start_time, r.start_height, r.start_hash) {
            (Some(start), None, None) => self.time_window(start, end).await?,
            (None, Some(height), None) => self.height_window(height, end).await?,
            (None, None, Some(hash)) => {
                let height = self
                    .reader
                    .height(&BlockKey::Header(parse(&hash, "start_hash")?))
                    .await?;
                self.height_window(height, end).await?
            },
            _ => {
                return Err(Status::invalid_argument(
                    "set exactly one of start_time, start_height or start_hash",
                ));
            },
        };
        Ok(Response::new(proto::HeaderWindowResponse::from(&window)))
    }

    async fn get_vid_share(
        &self,
        _: Request<proto::GetVidShareRequest>,
    ) -> Result<Response<proto::VidShareResponse>, Status> {
        unimplemented("VID shares")
    }

    async fn get_node_limits(
        &self,
        _: Request<proto::GetNodeLimitsRequest>,
    ) -> Result<Response<proto::NodeLimitsResponse>, Status> {
        Ok(Response::new(
            Limits {
                window_limit: WINDOW_LIMIT,
            }
            .into(),
        ))
    }

    async fn get_stake_table(
        &self,
        request: Request<proto::GetStakeTableRequest>,
    ) -> Result<Response<proto::StakeTableResponse>, Status> {
        let epoch = request.into_inner().epoch.map(EpochNumber::new);
        Ok(Response::new(self.stake_table(epoch).await?.into()))
    }

    async fn get_validators(
        &self,
        request: Request<proto::GetValidatorsRequest>,
    ) -> Result<Response<proto::ValidatorsResponse>, Status> {
        let epoch = EpochNumber::new(required(request.into_inner().epoch, "epoch")?);
        let (validators, ..) = self
            .membership(epoch)
            .await?
            .stake
            .ok_or_else(|| Status::not_found(format!("no validators of epoch {epoch}")))?;
        let mut validators: Vec<proto::Validator> = validators
            .into_values()
            .map(|validator| validator.into_inner().into())
            .collect();
        validators.sort_by(|a, b| a.account.cmp(&b.account));
        Ok(Response::new(proto::ValidatorsResponse { validators }))
    }

    async fn get_all_validators(
        &self,
        request: Request<proto::GetAllValidatorsRequest>,
    ) -> Result<Response<proto::ValidatorsResponse>, Status> {
        let r = request.into_inner();
        let epoch = EpochNumber::new(required(r.epoch, "epoch")?);
        let limit = required(r.limit, "limit")?;
        if limit > VALIDATORS_LIMIT {
            return Err(Status::invalid_argument(format!(
                "limit cannot be greater than {VALIDATORS_LIMIT}"
            )));
        }
        let offset = required(r.offset, "offset")?;
        let page = self.validators_page(epoch, offset, limit).await?;
        let page = page
            .ok_or_else(|| Status::not_found(format!("no validators stored for epoch {epoch}")))?;
        let validators = page.into_iter().map(Into::into).collect();
        Ok(Response::new(proto::ValidatorsResponse { validators }))
    }

    async fn get_proposal_participation(
        &self,
        _: Request<proto::GetProposalParticipationRequest>,
    ) -> Result<Response<proto::ParticipationResponse>, Status> {
        unimplemented("participation")
    }

    async fn get_vote_participation(
        &self,
        _: Request<proto::GetVoteParticipationRequest>,
    ) -> Result<Response<proto::ParticipationResponse>, Status> {
        unimplemented("participation")
    }

    /// The records of the epoch, or of the latest epoch with records, as the store got them from
    /// its consensus node, which checked them.
    async fn get_bootstrap_peers(
        &self,
        _: Request<proto::GetBootstrapPeersRequest>,
    ) -> Result<Response<proto::BootstrapPeersResponse>, Status> {
        Ok(Response::new(proto::BootstrapPeersResponse {
            urls: self.bootstrap.iter().map(Url::to_string).collect(),
        }))
    }

    async fn get_service_records(
        &self,
        request: Request<proto::GetServiceRecordsRequest>,
    ) -> Result<Response<proto::ServiceRecordsResponse>, Status> {
        let epoch = request.into_inner().epoch.map(EpochNumber::new);
        let (epoch, records) = self
            .reader
            .store()
            .service_records(epoch)
            .await
            .map_err(to_status)?
            .ok_or_else(|| Status::not_found("no service records for the epoch"))?;
        let records = records
            .into_iter()
            .map(|signed| {
                let invalid = |err| Status::internal(format!("a stored record is invalid: {err}"));
                let decoded = SignedServiceRecord::<SeqTypes>::decode(&signed).map_err(invalid)?;
                let record = decoded.verify().map_err(invalid)?;
                Ok(proto::ServiceRecord {
                    validator: decoded.signer.to_string(),
                    api_url: record.api_url.to_string(),
                    sequence: record.sequence,
                    signed,
                })
            })
            .collect::<Result<_, Status>>()?;
        Ok(Response::new(proto::ServiceRecordsResponse {
            epoch: *epoch,
            records,
        }))
    }
}

impl ApiService {
    /// The stake table of `epoch`, or of the epoch of the newest stored block.
    pub(crate) async fn stake_table(
        &self,
        epoch: Option<EpochNumber>,
    ) -> Result<StakeTableWithEpochNumber<SeqTypes>, Status> {
        let epoch = match epoch {
            Some(epoch) => epoch,
            None => {
                let newest = self
                    .reader
                    .newest()
                    .await?
                    .ok_or_else(|| Status::not_found("no block is stored yet"))?;
                EpochNumber::new(epoch_from_block_number(newest, self.epoch_height))
            },
        };
        let stake_table = self
            .reader
            .store()
            .stake_table(epoch)
            .await
            .map_err(to_status)?
            .ok_or_else(|| Status::not_found(format!("no stake table of epoch {epoch}")))?;
        Ok(StakeTableWithEpochNumber {
            epoch: Some(epoch),
            stake_table,
        })
    }

    /// The validators registered in `epoch`, by account, from the `offset`th on and at most `limit`
    /// of them, or `None` if the store does not keep the epoch's validators.
    pub(crate) async fn validators_page(
        &self,
        epoch: EpochNumber,
        offset: u64,
        limit: u64,
    ) -> Result<Option<Vec<RegisteredValidator<BLSPubKey>>>, Status> {
        let Some(registered) = self.membership(epoch).await?.validators else {
            return Ok(None);
        };
        let mut validators: Vec<_> = registered.into_values().collect();
        validators.sort_by_key(|validator| validator.account);
        let page = validators
            .into_iter()
            .skip(usize::try_from(offset).unwrap_or(usize::MAX))
            .take(usize::try_from(limit).unwrap_or(usize::MAX))
            .collect();
        Ok(Some(page))
    }

    /// Which heights the store has blocks, leaves and VID common data for, which it lacks, and
    /// which it pruned.
    pub(crate) async fn sync_status(&self) -> Result<SyncStatusQueryData, Status> {
        let bounds = self.reader.bounds().await?;
        let floor = bounds.floor.u64();
        let height = bounds.newest.map_or(0, |h| h.u64() + 1);
        let gaps = self.gaps(Missing::Item, floor..height).await?;
        let without_payload = self.gaps(Missing::Part(Part::PayloadStored), floor..height);
        let without_common = self.gaps(Missing::Part(Part::VidCommon), floor..height);
        let without_payload = [gaps.clone(), without_payload.await?].concat();
        let without_common = [gaps.clone(), without_common.await?].concat();
        Ok(SyncStatusQueryData {
            blocks: sync_status(floor, height, without_payload),
            leaves: sync_status(floor, height, gaps),
            vid_common: sync_status(floor, height, without_common),
            pruned_height: floor.checked_sub(1).map(|h| h as usize),
        })
    }

    /// The transactions and payload bytes of the stored heights from `from` to `to`, inclusive, of
    /// `namespace` only if given: from genesis and to the newest height when absent.
    pub(crate) async fn totals(
        &self,
        from: Option<u64>,
        to: Option<u64>,
        namespace: Option<u64>,
    ) -> Result<Totals, Status> {
        let namespace = namespace
            .map(|namespace| request::namespace(Some(namespace)))
            .transpose()?;
        let heights =
            BlockNumber::new(from.unwrap_or(0))..=BlockNumber::new(to.unwrap_or(u64::MAX));
        let totals = self
            .reader
            .store()
            .totals(heights, namespace)
            .await
            .map_err(to_status)?;
        Ok(totals.totals)
    }

    /// The headers whose timestamps are at least `start` and before `end`, at most
    /// [`WINDOW_LIMIT`] of them, with the header before them and, unless the limit cut the
    /// window short, the one after.
    ///
    /// Timestamps do not decrease with height, so the window's first height is found by a binary
    /// search over the stored heights.
    pub(crate) async fn time_window(
        &self,
        start: u64,
        end: u64,
    ) -> Result<TimeWindowQueryData<Header>, Status> {
        let newest = self
            .reader
            .newest()
            .await?
            .ok_or_else(|| Status::not_found("no block is stored yet"))?;
        let floor = self.reader.bounds().await?.floor.u64();
        let (mut low, mut high) = (floor, newest + 1);
        while low < high {
            let middle = low + (high - low) / 2;
            if self.header(middle).await?.timestamp() < start {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        let window = self.window_from(low, end, newest, low > floor).await?;
        if window.window.is_empty() && window.next.is_none() {
            return Err(Status::not_found(
                "no block is stored at or after the window yet",
            ));
        }
        Ok(window)
    }

    /// The headers from `height` on whose timestamps are before `end`, at most [`WINDOW_LIMIT`]
    /// of them, with the header before them and, unless the limit cut the window short, the one
    /// after.
    pub(crate) async fn height_window(
        &self,
        height: u64,
        end: u64,
    ) -> Result<TimeWindowQueryData<Header>, Status> {
        let newest = self
            .reader
            .newest()
            .await?
            .ok_or_else(|| Status::not_found("no block is stored yet"))?;
        let floor = self.reader.bounds().await?.floor.u64();
        self.window_from(height, end, newest, height > floor).await
    }

    /// The window starting at `first`, up to `newest`, with the header before it if `with_prev`;
    /// see [`Self::height_window`].
    async fn window_from(
        &self,
        first: u64,
        end: u64,
        newest: u64,
        with_prev: bool,
    ) -> Result<TimeWindowQueryData<Header>, Status> {
        let prev = match with_prev {
            true => Some(self.header(first - 1).await?),
            false => None,
        };
        let mut window = Vec::new();
        let mut next = None;
        for height in first..=newest {
            if window.len() == WINDOW_LIMIT {
                break;
            }
            let header = self.header(height).await?;
            if header.timestamp() >= end {
                next = Some(header);
                break;
            }
            window.push(header);
        }
        Ok(TimeWindowQueryData { window, prev, next })
    }

    async fn header(&self, height: u64) -> Result<Header, Status> {
        let item = self.reader.item(height, Wait::Briefly).await?;
        Ok(item.proposal.block_header().clone())
    }

    /// The ranges of heights in `within` that miss `what`, in height order.
    async fn gaps(&self, what: Missing, within: Range<u64>) -> Result<Vec<Range<u64>>, Status> {
        let mut gaps = Vec::new();
        let mut from = within.start;
        loop {
            let within = BlockNumber::new(from)..BlockNumber::new(within.end);
            let page = self
                .reader
                .store()
                .missing(what, within, GAP_PAGE, Order::OldestFirst)
                .await
                .map_err(to_status)?;
            let full = page.len() == GAP_PAGE;
            if let Some(last) = page.last() {
                from = last.end.u64();
            }
            gaps.extend(page.into_iter().map(|gap| gap.start.u64()..gap.end.u64()));
            if !full {
                return Ok(gaps);
            }
        }
    }

    /// What the store keeps of `epoch`.
    pub(crate) async fn membership(&self, epoch: EpochNumber) -> Result<EpochMembership, Status> {
        self.reader
            .store()
            .membership(epoch)
            .await
            .map_err(to_status)
    }
}

/// The status of the heights before `height`: pruned before `floor`, missing in `missing`, and
/// present otherwise.
fn sync_status(floor: u64, height: u64, mut missing: Vec<Range<u64>>) -> ResourceSyncStatus {
    missing.sort_by_key(|gap| gap.start);
    let range = |start: u64, end: u64, status| SyncStatusRange {
        start: start as usize,
        end: end as usize,
        status,
    };
    let mut ranges = Vec::new();
    if floor > 0 {
        ranges.push(range(0, floor, SyncStatus::Pruned));
    }
    let mut cursor = floor;
    let mut count = 0;
    for gap in missing {
        let start = gap.start.max(cursor);
        if start >= gap.end {
            continue;
        }
        if start > cursor {
            ranges.push(range(cursor, start, SyncStatus::Present));
        }
        match ranges.last_mut() {
            Some(last) if last.status == SyncStatus::Missing && last.end == start as usize => {
                last.end = gap.end as usize;
            },
            _ => ranges.push(range(start, gap.end, SyncStatus::Missing)),
        }
        count += gap.end - start;
        cursor = gap.end;
    }
    if cursor < height {
        ranges.push(range(cursor, height, SyncStatus::Present));
    }
    ResourceSyncStatus {
        missing: count as usize,
        ranges,
    }
}

fn unimplemented<T>(what: &str) -> Result<T, Status> {
    Err(Status::unimplemented(format!(
        "this API service does not serve {what} yet"
    )))
}
