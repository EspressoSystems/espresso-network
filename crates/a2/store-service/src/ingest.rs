//! The store service's share of the decide log of the deployment's consensus node.
//!
//! Consensus shares its entries out among the store services of the deployment, which all write to
//! one store, so each service sees only some heights. A service copies the entries it gets into the
//! store, with the state after each block, and the stake tables and service records the stream
//! carries. It acknowledges each entry, which lets consensus free it, once the store has the
//! entry's payload, or once the entry is final and no payload can come any more.
//!
//! Each entry is checked against the blocks the store holds before and after it, so that a service
//! pointed at the wrong node, or a store restored to the wrong place, does not mix two chains.
//! What the node's own consensus sends is not verified otherwise. Entries carry no payloads: those
//! come through the node's payload stream ([`payloads`]), to whichever service takes them.

use std::{collections::BTreeMap, net::SocketAddr, time::Duration};

use alloy::primitives::{Address, U256};
use anyhow::{Context, anyhow, ensure};
use committable::{Commitment, Committable};
use consensus_api::{
    BODY_FORMAT, DecideLogClient, FINALITY_VIEWS,
    proto::{
        AckRequest, Decided, HeightRange, StakeTable, Start, State, SubscribeRequest,
        blocks_frontier, body, certificate2, stake_table, state, state_cert,
        subscribe_response::Event, vid_common,
    },
};
use espresso_types::{
    Leaf2, Payload, SeqTypes,
    v0_3::{EventKey, RewardAmount, StakeTableEvent},
    v0_4::RewardAccountV2,
};
use futures::StreamExt;
use hotshot_types::{
    PeerConfig,
    data::{
        BlockNumber, EpochNumber, VidCommitment, VidCommon, ViewNumber, ns_table::parse_ns_table,
    },
    simple_certificate::{Certificate1, Certificate2, LightClientStateUpdateCertificateV2},
    traits::{
        BlockPayload, EncodeBytes,
        block_contents::{BlockHeader, GENESIS_VID_NUM_STORAGE_NODES},
    },
    vid::{
        advz::advz_scheme,
        avidm::{AvidMScheme, init_avidm_param},
        avidm_gf2::{AvidmGf2Common, AvidmGf2Scheme, init_avidm_gf2_param},
    },
};
use jf_advz::VidScheme;
use store_api::{BlockState, EpochMembership, Item, Parts, Store, wire};
use tokio::time::{interval, sleep};
use tonic::transport::Channel;

use crate::{LocalStore, with_causes};

#[cfg(all(test, feature = "postgres"))]
mod bench;
pub mod payloads;
#[cfg(test)]
mod tests;

/// The body formats this service reads: the one consensus nodes of this version write, and any a
/// later release will write.
///
/// A format is added here, with its decoding in [`decode`], a release before consensus nodes
/// write it.
const BODY_FORMATS: [u32; 1] = [BODY_FORMAT];

/// How long to wait before reconnecting after the connection fails.
const RECONNECT_DELAY: Duration = Duration::from_secs(1);

/// How often to acknowledge what was stored, in one call for all of it.
const ACK_INTERVAL: Duration = Duration::from_millis(50);

/// Ingests from the decide log at `addr` into `store`, reconnecting whenever the connection fails.
///
/// It stops at an entry that breaks the chain the store holds or cannot be taken at all, since
/// that entry would come again after every reconnect.
pub async fn run(addr: SocketAddr, store: &LocalStore) -> anyhow::Error {
    loop {
        let ingested = async {
            let mut client = DecideLogClient::connect(format!("http://{addr}"))
                .await
                .context("connecting to the decide log")?;
            ingest(&mut client, store).await
        };
        match ingested.await {
            Ok(()) => tracing::warn!(%addr, "decide log stream ended; reconnecting"),
            Err(err) if err.is::<ChainBroken>() || err.is::<BadEntry>() => {
                tracing::error!(%addr, err = %with_causes(&err), "stopped ingesting");
                return err;
            },
            Err(err) => {
                tracing::warn!(%addr, err = %with_causes(&err), "ingesting failed; reconnecting")
            },
        }
        sleep(RECONNECT_DELAY).await;
    }
}

/// An entry that does not fit the chain the store holds.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ChainBroken(String);

/// An entry that cannot be taken, such as one that does not decode, or a stream that breaks the
/// decide log's protocol.
#[derive(Debug, thiserror::Error)]
#[error("{0:#}")]
pub struct BadEntry(anyhow::Error);

/// Ingests until the stream ends or fails.
///
/// What this service was sent and did not acknowledge goes to another subscription, or to this one
/// after it reconnects, so nothing is missed.
async fn ingest(client: &mut DecideLogClient<Channel>, store: &LocalStore) -> anyhow::Result<()> {
    // Reads only the mark: no event lies after the last block.
    let events_until = store.events((u64::MAX, 0), 0, 0).await?.until;
    let mut stream = client
        .subscribe(SubscribeRequest { events_until })
        .await?
        .into_inner();
    let mut chain = Chain::default();
    let mut acks = interval(ACK_INTERVAL);
    loop {
        tokio::select! {
            response = stream.next() => {
                let Some(response) = response else {
                    return Ok(());
                };
                // An event this service does not know decodes to none, and would come again.
                let event = response?
                    .event
                    .ok_or_else(|| BadEntry(anyhow!("a subscribe response without an event")))?;
                receive(store, &mut chain, event).await?;
            },
            _ = acks.tick() => {
                let ranges = chain.take_ackable();
                if !ranges.is_empty() {
                    client.ack(AckRequest { ranges }).await?;
                }
            },
        }
    }
}

/// Takes `event` into `chain` and `store`.
async fn receive(store: &LocalStore, chain: &mut Chain, event: Event) -> anyhow::Result<()> {
    match event {
        Event::Start(start) => begin(store, chain, start).await?,
        Event::Progress(progress) => chain.progress(progress.newest_view),
        Event::Decided(decided) => {
            let entry = decode(decided).map_err(BadEntry)?;
            check(store, &entry).await?;
            let (height, view) = (entry.proposal.height(), entry.view);
            chain.progress(view);
            let commitment = entry.proposal.payload_commitment();
            let (item, parts) = finish(entry).map_err(BadEntry)?;
            store.save_block(&item, &parts).await?;
            // The payload may have reached the store already, through any service.
            let complete = store.payload_status(&commitment).await?.held;
            chain.stored(height, view, complete);
        },
        Event::StakeTable(table) => save_stake_table(store, table).await?,
        Event::ServiceRecords(records) => {
            let epoch = EpochNumber::new(records.epoch);
            store.save_service_records(epoch, records.records).await?
        },
        Event::StakeEvents(sent) => {
            let events: Vec<(EventKey, StakeTableEvent)> = serde_json::from_slice(&sent.events)
                .context("stake-table events")
                .map_err(BadEntry)?;
            store.save_events(sent.until, events).await?
        },
    }
    Ok(())
}

/// Takes the start of the stream: the format and finality it announces, and the earliest entry
/// the node keeps.
///
/// The heights before the earliest entry that the store lacks must come from elsewhere; they are
/// logged.
async fn begin(store: &LocalStore, chain: &mut Chain, start: Start) -> anyhow::Result<()> {
    if !BODY_FORMATS.contains(&start.body_format) {
        let err = anyhow!(
            "the decide log sends bodies of format {}, this service reads {BODY_FORMATS:?}",
            start.body_format
        );
        return Err(BadEntry(err).into());
    }
    chain.finality_views = start.finality_views;
    chain.progress(start.newest_view);
    let (Some(earliest), Some(newest)) = (start.earliest_height, store.bounds().await?.newest)
    else {
        return Ok(());
    };
    if earliest > *newest + 1 {
        tracing::warn!(
            missing = ?(*newest + 1..earliest),
            "consensus no longer holds these heights; the API services fill them"
        );
    }
    Ok(())
}

/// Stores the stake table of `table`, and the epoch's membership it carries, unless they do not
/// decode.
async fn save_stake_table(store: &LocalStore, table: StakeTable) -> anyhow::Result<()> {
    let epoch = table.epoch;
    let decoded = match table.table {
        Some(stake_table::Table::PeerConfigs(bytes)) => {
            wire::decode::<Vec<PeerConfig<SeqTypes>>>(&bytes)
        },
        None => Err(anyhow!("a stake table of no type this service knows")),
    };
    match decoded {
        Ok(decoded) => {
            store
                .save_stake_table(EpochNumber::new(epoch), &decoded)
                .await?
        },
        Err(err) => tracing::warn!(
            epoch,
            err = %with_causes(&err),
            "ignoring a stake table that does not decode",
        ),
    }
    if table.membership.is_empty() {
        return Ok(());
    }
    match serde_json::from_slice::<EpochMembership>(&table.membership) {
        Ok(membership) => {
            store
                .save_membership(EpochNumber::new(epoch), membership)
                .await
        },
        Err(err) => {
            tracing::warn!(
                epoch,
                err = %with_causes(&err),
                "ignoring a membership that does not decode",
            );
            Ok(())
        },
    }
}

/// A decide log entry with its consensus objects decoded.
struct Entry {
    proposal: Leaf2,
    view: u64,
    cert1: Certificate1<SeqTypes>,
    cert2: Option<Certificate2<SeqTypes>>,
    vid_common: Option<AvidmGf2Common>,
    state_cert: Option<LightClientStateUpdateCertificateV2<SeqTypes>>,
    state: Option<State>,
}

/// Checks that `entry` fits the blocks the store holds at the heights before and after it, and any
/// block it holds at its own height.
async fn check(store: &LocalStore, entry: &Entry) -> anyhow::Result<()> {
    let height = entry.proposal.height();
    let hash = entry.proposal.commit();
    let stored = |height: u64| async move {
        let item = store.item(BlockNumber::new(height)).await?;
        anyhow::Ok(item.map(|item| item.proposal))
    };
    if let Some(stored) = stored(height).await?
        && stored.commit() != hash
    {
        return Err(ChainBroken(format!(
            "block {hash} at height {height}, but the chain has {}",
            stored.commit()
        ))
        .into());
    }
    if let Some(before) = height.checked_sub(1)
        && let Some(parent) = stored(before).await?
        && parent.commit() != entry.proposal.parent_commitment()
    {
        return Err(ChainBroken(format!(
            "block at height {height} names parent {}, but the block before it is {}",
            entry.proposal.parent_commitment(),
            parent.commit()
        ))
        .into());
    }
    if let Some(child) = stored(height + 1).await?
        && child.parent_commitment() != hash
    {
        return Err(ChainBroken(format!(
            "block {hash} at height {height} is not the parent of the block after it"
        ))
        .into());
    }
    Ok(())
}

/// The heights this service stored and has not acknowledged yet, and the newest view, which tells
/// when they are final.
///
/// A height is final once its view is `finality_views` behind the newest view; then nothing more
/// comes for it.
struct Chain {
    /// Stored heights not acknowledged yet, with their view and whether the store has their
    /// payload.
    unacked: BTreeMap<u64, (u64, bool)>,

    newest_view: u64,

    /// As the stream's start announces it.
    finality_views: u64,
}

impl Default for Chain {
    fn default() -> Self {
        Self {
            unacked: BTreeMap::new(),
            newest_view: 0,
            finality_views: FINALITY_VIEWS,
        }
    }
}

impl Chain {
    fn progress(&mut self, view: u64) {
        self.newest_view = self.newest_view.max(view);
    }

    fn stored(&mut self, height: u64, view: u64, complete: bool) {
        self.unacked.insert(height, (view, complete));
    }

    /// The ranges of stored heights that have their payloads or are final, which it then forgets.
    ///
    /// A final height without its payload is left to the API services.
    fn take_ackable(&mut self) -> Vec<HeightRange> {
        let newest = self.newest_view;
        let finality = self.finality_views;
        let ackable: Vec<u64> = self
            .unacked
            .iter()
            .filter(|(_, (view, complete))| *complete || view + finality <= newest)
            .map(|(height, _)| *height)
            .collect();
        let mut ranges: Vec<HeightRange> = Vec::new();
        for height in ackable {
            let (_, complete) = self
                .unacked
                .remove(&height)
                .expect("ackable heights are unacked");
            if !complete {
                tracing::warn!(height, "the payload of a final height is not stored yet");
            }
            match ranges.last_mut() {
                Some(range) if range.end == height => range.end += 1,
                _ => ranges.push(HeightRange {
                    start: height,
                    end: height + 1,
                }),
            }
        }
        ranges
    }
}

fn decode(entry: Decided) -> anyhow::Result<Entry> {
    let body = entry.body.context("an entry without a body")?;
    ensure!(
        BODY_FORMATS.contains(&body.format),
        "an entry body of format {}, this service reads {BODY_FORMATS:?}",
        body.format
    );
    let proposal: Leaf2 = match body.proposal {
        Some(body::Proposal::Leaf2(bytes)) => wire::decode(&bytes),
        None => Err(anyhow!("a proposal of no type this service knows")),
    }
    .context("decoding the proposal")?;
    ensure!(
        proposal.height() == entry.height,
        "the entry at height {} holds a proposal of height {}",
        entry.height,
        proposal.height()
    );
    let hash: Commitment<Leaf2> = wire::decode(&entry.block_hash).context("decoding the hash")?;
    ensure!(
        proposal.commit() == hash,
        "the entry at height {} names a block hash its proposal does not have",
        entry.height
    );
    Ok(Entry {
        proposal,
        view: entry.view,
        cert1: match body.cert1 {
            Some(body::Cert1::Certificate1(bytes)) => wire::decode(&bytes),
            None => Err(anyhow!("a certificate of no type this service knows")),
        }
        .context("decoding the Certificate1")?,
        cert2: body
            .cert2
            .map(|cert2| match cert2.certificate {
                Some(certificate2::Certificate::Certificate2(bytes)) => wire::decode(&bytes),
                None => Err(anyhow!("a certificate of no type this service knows")),
            })
            .transpose()
            .context("decoding the Certificate2")?,
        vid_common: body
            .vid_common
            .map(|common| match common.common {
                Some(vid_common::Common::AvidmGf2Common(bytes)) => wire::decode(&bytes),
                None => Err(anyhow!("VID common data of no type this service knows")),
            })
            .transpose()
            .context("decoding the VID common data")?,
        state_cert: body
            .state_cert
            .map(|cert| match cert.certificate {
                Some(state_cert::Certificate::LightClientStateUpdateCertificateV2(bytes)) => {
                    wire::decode(&bytes)
                },
                None => Err(anyhow!("a certificate of no type this service knows")),
            })
            .transpose()
            .context("decoding the state certificate")?,
        state: body.state,
    })
}

/// `entry` as the store keeps it, checked that its certificate certifies its proposal.
///
/// The genesis block gets its VID common data, which consensus does not disperse. A state that
/// does not decode is left out.
fn finish(entry: Entry) -> anyhow::Result<(Item, Parts)> {
    let height = entry.proposal.height();
    ensure!(
        entry.cert1.data.leaf_commit == entry.proposal.commit(),
        "the certificate of height {height} does not certify its proposal"
    );
    let mut vid_common = entry.vid_common.map(VidCommon::V2);
    if vid_common.is_none() && entry.proposal.view_number() == ViewNumber::genesis() {
        match genesis_vid_common(&entry.proposal) {
            Ok(common) => vid_common = Some(common),
            Err(err) => {
                tracing::warn!(
                    err = %with_causes(&err),
                    "failed to compute the genesis VID common data",
                )
            },
        }
    }
    let state = entry.state.and_then(|state| {
        block_state(state)
            .inspect_err(|err| {
                tracing::warn!(
                    height,
                    err = %with_causes(&err),
                    "ignoring a state that does not decode",
                )
            })
            .ok()
    });
    let parts = Parts {
        vid_common,
        cert2: entry.cert2,
        state_cert: entry.state_cert,
        certs_known: true,
        state,
        // The store gives the height what it holds of the payload.
        payload_info: None,
        payload_index: None,
    };
    let item = Item {
        proposal: entry.proposal,
        cert1: entry.cert1,
    };
    Ok((item, parts))
}

fn block_state(state: State) -> anyhow::Result<BlockState> {
    let frontier = state
        .frontier
        .map(|frontier| match frontier.frontier {
            Some(blocks_frontier::Frontier::BlocksFrontier(bytes)) => wire::decode(&bytes),
            None => Err(anyhow!("a frontier of no type this service knows")),
        })
        .transpose()
        .context("decoding the frontier")?;
    let chain_config = match state.config {
        Some(state::Config::ChainConfig(bytes)) => wire::decode(&bytes),
        None => Err(anyhow!("a chain config of no type this service knows")),
    }
    .context("decoding the chain config")?;
    let reward_changes = state
        .reward_changes
        .into_iter()
        .map(|balance| {
            let account = Address::try_from(balance.account.as_ref())
                .context("an address not of 20 bytes")?;
            ensure!(balance.amount.len() == 32, "an amount not of 32 bytes");
            Ok((
                RewardAccountV2(account),
                RewardAmount(U256::from_be_slice(&balance.amount)),
            ))
        })
        .collect::<anyhow::Result<_>>()
        .context("decoding reward changes")?;
    Ok(BlockState {
        frontier,
        chain_config,
        reward_changes,
    })
}

/// The VID common data of the genesis block, computed as consensus would have dispersed it.
fn genesis_vid_common(proposal: &Leaf2) -> anyhow::Result<VidCommon> {
    let bytes = Payload::empty().0.encode();
    let header = proposal.block_header();
    let ns_table = || parse_ns_table(bytes.len(), &header.metadata().encode());
    let (commit, common) = match header.payload_commitment() {
        VidCommitment::V0(_) => {
            let disperse = advz_scheme(GENESIS_VID_NUM_STORAGE_NODES).disperse(&bytes)?;
            (
                VidCommitment::V0(disperse.commit),
                VidCommon::V0(disperse.common),
            )
        },
        VidCommitment::V1(_) => {
            let param = init_avidm_param(GENESIS_VID_NUM_STORAGE_NODES)?;
            let weights = vec![1; GENESIS_VID_NUM_STORAGE_NODES];
            let (commit, _) = AvidMScheme::ns_disperse(&param, &weights, &bytes, ns_table())
                .map_err(|err| anyhow!("{err:?}"))?;
            (VidCommitment::V1(commit), VidCommon::V1(param))
        },
        VidCommitment::V2(_) => {
            let param = init_avidm_gf2_param(GENESIS_VID_NUM_STORAGE_NODES)?;
            let (commit, common) = AvidmGf2Scheme::commit(&param, &bytes, ns_table())
                .map_err(|err| anyhow!("{err:?}"))?;
            (VidCommitment::V2(commit), VidCommon::V2(common))
        },
    };
    ensure!(
        commit == header.payload_commitment(),
        "the genesis VID commitment {commit} does not match the header's"
    );
    Ok(common)
}
