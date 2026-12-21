//! Ingesting from a decide log that the tests drive.

use std::{
    net::SocketAddr,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use alloy::primitives::{Address, U256};
use bytes::Bytes;
use committable::Committable;
use consensus_api::{
    BODY_FORMAT, DecideLogServer,
    payloads::{PayloadAck, PayloadHead, read_frame, write_payload},
    proto::{
        self as proto, AckRequest, AckResponse, BlocksFrontier, Body, Decided, Progress,
        RewardBalance, ServiceRecords, StakeEvents, StakeTable, Start, State, SubscribeRequest,
        SubscribeResponse, blocks_frontier, body, decide_log_server::DecideLog, stake_table, state,
        subscribe_response::Event, vid_common,
    },
};
use espresso_types::{
    BLOCK_MERKLE_TREE_HEIGHT, BlockMerkleTree, ChainConfig, Leaf2, Payload, SeqTypes,
    v0_3::{EventKey, RewardAmount, StakeTableEvent},
    v0_4::RewardAccountV2,
};
use futures::{
    StreamExt, TryStreamExt,
    channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded},
    stream::{self, BoxStream},
};
use hotshot_types::{
    PeerConfig,
    data::{
        BlockNumber, EpochNumber, QuorumProposal2, QuorumProposalWrapper, VidCommon, ViewNumber,
    },
    traits::{BlockPayload, EncodeBytes, signature_key::SchemeId},
};
use jf_merkle_tree_compat::{AppendableMerkleTreeScheme, MerkleTreeScheme};
use prost::Message;
use store_api::{
    BlockState, EpochMembership, Item, Missing, Order, Part, PayloadSource, Store, wire,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    time::{sleep, timeout},
};
use tonic::{
    Request, Response, Status,
    transport::{Server, server::TcpIncoming},
};

use super::{BadEntry, ChainBroken, payloads};
use crate::{
    LocalStore,
    chain::conformance::payload_commitment,
    epochs::tests::signed_record,
    payload::StagedBytes,
    tests::{genesis, memory_store},
};

/// Decided blocks are stored and acknowledged once final.
#[tokio::test]
async fn ingests_decided_blocks() {
    let (log, entries, _offers) = FakeLog::new();
    let store = ingesting(&log).await;
    let items = chain(3).await;
    entries.unbounded_send(start(2, 0)).unwrap();
    for item in &items {
        entries.unbounded_send(entry(item, None)).unwrap();
    }
    eventually(async || store.bounds().await.unwrap().newest == Some(BlockNumber::new(2))).await;
    for item in &items {
        let stored = store.item(item.height()).await.unwrap();
        assert_eq!(stored.as_ref(), Some(item));
    }
    // Only the block two views behind the newest is final; no payload came for any.
    eventually(async || log.acked() == vec![(0, 1)]).await;

    entries
        .unbounded_send(Event::Progress(Progress { newest_view: 4 }))
        .unwrap();
    eventually(async || log.acked() == vec![(0, 1), (1, 3)]).await;
}

/// An offered payload is stored and acknowledged, and the block that has it is acknowledged
/// before it is final.
#[tokio::test]
async fn takes_and_acknowledges_offered_payloads() {
    let (log, entries, offers) = FakeLog::new();
    let store = ingesting(&log).await;
    let items = chain(2).await;
    let commitment = items[1].proposal.payload_commitment();
    let encoded = wire::encode(&commitment).unwrap();
    // Longer than a chunk the service reads.
    let payload = Bytes::from(vec![7; consensus_api::payloads::CHUNK_SIZE + 3]);
    let head = PayloadHead {
        view: 1,
        payload_commitment: encoded.clone(),
        ns_table: Bytes::copy_from_slice(&Payload::empty().1.encode()),
        size: payload.len() as u64,
    };
    offers.unbounded_send((head, payload.clone())).unwrap();
    eventually(async || log.acked_payloads() == vec![(1, encoded.clone())]).await;
    let Some(PayloadSource::Chunks(chunks)) = store.payload(&commitment, None).await.unwrap()
    else {
        panic!("the payload is held");
    };
    let chunks: Vec<Bytes> = chunks.try_collect().await.unwrap();
    assert_eq!(Bytes::from(chunks.concat()), payload);

    entries.unbounded_send(start(20, 0)).unwrap();
    for item in &items {
        entries.unbounded_send(entry(item, None)).unwrap();
    }
    eventually(async || log.acked() == vec![(1, 2)]).await;
    // The payload came with its index. The empty namespace table does not fit the payload, so the
    // index is one that was refused.
    let heights = BlockNumber::new(1)..BlockNumber::new(2);
    let missing = store.missing(Missing::Part(Part::Index), heights, 1, Order::OldestFirst);
    assert_eq!(missing.await.unwrap(), vec![]);
    let totals = store.totals(BlockNumber::new(1)..=BlockNumber::new(1), None);
    assert_eq!(totals.await.unwrap().refused, 1);

    // An empty payload is complete with its head, and the next head follows it.
    let empty = Payload::empty().1;
    let head = PayloadHead {
        view: 2,
        payload_commitment: wire::encode(&payload_commitment(8)).unwrap(),
        ns_table: Bytes::copy_from_slice(&empty.encode()),
        size: 0,
    };
    offers.unbounded_send((head.clone(), Bytes::new())).unwrap();
    let mut second = head;
    second.view = 3;
    second.payload_commitment = wire::encode(&payload_commitment(9)).unwrap();
    offers.unbounded_send((second, Bytes::new())).unwrap();
    eventually(async || log.acked_payloads().len() == 3).await;
}

/// A service whose staging area is full closes its payload stream after the acknowledgement that
/// filled it, so that consensus hands the next payloads to other services, and takes payloads
/// again once uploads bring it a quarter below the limit.
#[tokio::test]
async fn takes_no_payloads_while_the_staging_area_is_full() {
    let (log, _entries, offers) = FakeLog::new();
    let addr = serve_payloads(&log).await;
    let (staged, staged_rx) = watch::channel(0);
    let limit = payloads::StagingLimit {
        staged: StagedBytes::from_receiver(staged_rx),
        max: 10,
    };
    let store = memory_store(None);
    tokio::spawn(async move { payloads::run(addr, &store, Some(limit)).await });
    eventually(async || log.payload_streams.load(Ordering::SeqCst) == 1).await;

    // The payload the service takes next fills its staging area.
    staged.send_replace(10);
    let empty = Payload::empty().1;
    let encoded = wire::encode(&payload_commitment(8)).unwrap();
    let head = PayloadHead {
        view: 2,
        payload_commitment: encoded.clone(),
        ns_table: Bytes::copy_from_slice(&empty.encode()),
        size: 0,
    };
    offers.unbounded_send((head, Bytes::new())).unwrap();
    eventually(async || log.acked_payloads() == vec![(2, encoded.clone())]).await;
    eventually(async || offers.is_closed()).await;
    sleep(Duration::from_millis(200)).await;
    assert_eq!(log.payload_streams.load(Ordering::SeqCst), 1);

    // Just below the limit is not room enough.
    staged.send_replace(9);
    sleep(Duration::from_millis(200)).await;
    assert_eq!(log.payload_streams.load(Ordering::SeqCst), 1);

    // Uploads make room.
    staged.send_replace(7);
    eventually(async || log.payload_streams.load(Ordering::SeqCst) == 2).await;
}

/// The state after a block, the stake tables with the membership they carry, and the service
/// records are stored, leaving out what does not decode.
#[tokio::test]
async fn stores_the_state_stake_tables_and_records() {
    let (log, entries, _offers) = FakeLog::new();
    let store = ingesting(&log).await;
    let items = chain(1).await;
    let rewards = vec![(
        RewardAccountV2(Address::repeat_byte(7)),
        RewardAmount(U256::from(9)),
    )];
    let state = State {
        frontier: None,
        config: Some(state::Config::ChainConfig(
            wire::encode(&ChainConfig::default()).unwrap(),
        )),
        reward_changes: vec![RewardBalance {
            account: Bytes::copy_from_slice(&[7; 20]),
            amount: Bytes::copy_from_slice(&U256::from(9).to_be_bytes::<32>()),
        }],
    };
    let table: Vec<PeerConfig<SeqTypes>> = Vec::new();
    let epoch = EpochNumber::new(3);
    let record = signed_record(*epoch, 0, 1, "api");
    let mut membership = EpochMembership::default();
    membership.stake = Some((Default::default(), None, None, SchemeId::Bls));
    membership.validators = Some(Default::default());
    let events = [
        start(20, 0),
        entry(&items[0], Some(state)),
        Event::StakeTable(StakeTable {
            epoch: *epoch,
            table: Some(stake_table::Table::PeerConfigs(
                wire::encode(&table).unwrap(),
            )),
            membership: serde_json::to_vec(&membership).unwrap().into(),
        }),
        Event::StakeTable(StakeTable {
            epoch: *epoch + 1,
            table: Some(stake_table::Table::PeerConfigs(Bytes::from_static(
                b"garbage",
            ))),
            membership: Bytes::from_static(b"garbage"),
        }),
        Event::ServiceRecords(ServiceRecords {
            epoch: *epoch,
            records: vec![record.clone(), Bytes::from_static(b"garbage")],
        }),
    ];
    for event in events {
        entries.unbounded_send(event).unwrap();
    }
    let records = Some((epoch, vec![record]));
    eventually(async || store.service_records(Some(epoch)).await.unwrap() == records).await;
    assert_eq!(store.stake_table(epoch).await.unwrap(), Some(table));
    assert_eq!(store.stake_table(epoch + 1).await.unwrap(), None);
    assert_eq!(store.membership(epoch).await.unwrap(), membership);
    let none = EpochMembership::default();
    assert_eq!(store.membership(epoch + 1).await.unwrap(), none);
    let state = BlockState {
        frontier: None,
        chain_config: ChainConfig::default(),
        reward_changes: rewards,
    };
    let stored = store.state(BlockNumber::new(0)).await.unwrap();
    assert_eq!(stored, Some(state));
}

/// A subscription names the L1 block up to which the store holds every stake-table event, and
/// the events sent are stored with their mark.
#[tokio::test]
async fn stores_the_stake_events_after_its_mark() {
    let (log, entries, _offers) = FakeLog::new();
    let held = vec![stake_event((1, 0))];
    let store = memory_store(None);
    store.save_events(2, held.clone()).await.unwrap();
    let addr = serve(&log).await;
    let ingesting = store.clone();
    tokio::spawn(async move { super::run(addr, &ingesting).await });
    let sent = vec![stake_event((3, 0)), stake_event((3, 1))];
    let events = [
        start(20, 0),
        Event::StakeEvents(StakeEvents {
            until: 4,
            events: serde_json::to_vec(&sent).unwrap().into(),
        }),
    ];
    for event in events {
        entries.unbounded_send(event).unwrap();
    }
    eventually(async || store.events((0, 0), u64::MAX, 10).await.unwrap().until == Some(4)).await;
    assert_eq!(log.events_until.lock().unwrap()[0], Some(2));
    let stored = store.events((0, 0), u64::MAX, 10).await.unwrap().events;
    assert_eq!(stored, [held, sent].concat());
}

/// Events that do not decode stop ingesting and leave the store's mark, as skipping them would
/// claim events the store lacks.
#[tokio::test]
async fn unreadable_stake_events_stop_ingesting() {
    let (log, entries, _offers) = FakeLog::new();
    let events = [
        start(20, 0),
        Event::StakeEvents(StakeEvents {
            until: 4,
            events: Bytes::from_static(b"garbage"),
        }),
    ];
    for event in events {
        entries.unbounded_send(event).unwrap();
    }
    let store = memory_store(None);
    let err = stopped(&log, &store).await;
    assert!(err.is::<BadEntry>(), "{err:#}");
    let held = store.events((0, 0), u64::MAX, 10).await.unwrap();
    assert_eq!(held.until, None);
}

/// An L1 event at `key`.
fn stake_event(key: EventKey) -> (EventKey, StakeTableEvent) {
    let validator = alloy::primitives::Address::with_last_byte(key.1 as u8);
    let exit = hotshot_contract_adapter::sol_types::StakeTableV3::ValidatorExit { validator };
    (key, StakeTableEvent::Deregister(exit))
}

/// A block that differs from the one the store holds at its height stops ingesting, and the
/// store keeps its block.
#[tokio::test]
async fn a_broken_chain_stops_ingesting() {
    let (log, entries, _offers) = FakeLog::new();
    let items = chain(2).await;
    let mut other = items[1].clone();
    *other.proposal.block_header_mut().payload_commitment_mut() = payload_commitment(99);
    other.cert1.data.leaf_commit = other.proposal.commit();
    let events = [
        start(20, 0),
        entry(&items[0], None),
        entry(&items[1], None),
        entry(&other, None),
    ];
    for event in events {
        entries.unbounded_send(event).unwrap();
    }
    let store = memory_store(None);
    let err = stopped(&log, &store).await;
    assert!(err.is::<ChainBroken>(), "{err:#}");
    let stored = store.item(BlockNumber::new(1)).await.unwrap();
    assert_eq!(stored.as_ref(), Some(&items[1]));
}

/// An entry that does not decode, one of a type the service does not know, or a stream of bodies
/// of another format, stops ingesting.
#[tokio::test]
async fn an_unreadable_entry_stops_ingesting() {
    let items = chain(1).await;
    let Event::Decided(mut garbled) = entry(&items[0], None) else {
        unreachable!()
    };
    let mut unknown = garbled.clone();
    garbled.body.as_mut().unwrap().proposal =
        Some(body::Proposal::Leaf2(Bytes::from_static(b"garbage")));
    unknown.body.as_mut().unwrap().proposal = None;
    let mut other_format = start(20, 0);
    let Event::Start(start) = &mut other_format else {
        unreachable!()
    };
    start.body_format = BODY_FORMAT + 1;
    for events in [
        vec![self::start(20, 0), Event::Decided(garbled)],
        vec![self::start(20, 0), Event::Decided(unknown)],
        vec![other_format],
    ] {
        let (log, entries, _offers) = FakeLog::new();
        for event in events {
            entries.unbounded_send(event).unwrap();
        }
        let store = memory_store(None);
        let err = stopped(&log, &store).await;
        assert!(err.is::<BadEntry>(), "{err:#}");
        assert_eq!(store.bounds().await.unwrap().newest, None);
    }
}

/// The bytes of a decide log entry with its proposal, certificate, VID common data and state.
///
/// Consensus nodes of other versions send them, so they must not change: a change adds fields or
/// types, which leaves these bytes readable, and needs a new file rather than an edited one.
/// `data/v<format>/decided.bin` holds the bytes in the body format nodes of this version write;
/// the files of the other formats this service reads stay, and must still be read. A release that
/// adds reading a format adds its file, as the later release that writes the format will send it.
/// On a mismatch the test writes the bytes it got to `data/v<format>/decided-actual.bin`.
#[tokio::test]
async fn a_decided_entry_does_not_change() {
    let item = &chain(1).await[0];
    let VidCommon::V2(common) = super::genesis_vid_common(&item.proposal).unwrap() else {
        unreachable!()
    };
    let mut blocks = BlockMerkleTree::new(BLOCK_MERKLE_TREE_HEIGHT);
    blocks.push(item.proposal.block_header().commit()).unwrap();
    let frontier = blocks.lookup(0).expect_ok().unwrap().1;
    let state = State {
        frontier: Some(BlocksFrontier {
            frontier: Some(blocks_frontier::Frontier::BlocksFrontier(
                wire::encode(&frontier).unwrap(),
            )),
        }),
        config: Some(state::Config::ChainConfig(
            wire::encode(&ChainConfig::default()).unwrap(),
        )),
        reward_changes: vec![RewardBalance {
            account: Bytes::copy_from_slice(&[7; 20]),
            amount: Bytes::copy_from_slice(&U256::from(9).to_be_bytes::<32>()),
        }],
    };
    let Event::Decided(mut decided) = entry(item, Some(state)) else {
        unreachable!()
    };
    decided.body.as_mut().unwrap().vid_common = Some(proto::VidCommon {
        common: Some(vid_common::Common::AvidmGf2Common(
            wire::encode(&common).unwrap(),
        )),
    });

    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("data");
    let current = data.join(format!("v{BODY_FORMAT}"));
    let expected = std::fs::read(current.join("decided.bin")).unwrap_or_default();
    let actual = decided.encode_to_vec();
    if actual != expected {
        std::fs::create_dir_all(&current).unwrap();
        std::fs::write(current.join("decided-actual.bin"), &actual).unwrap();
        panic!("changed; see data/v{BODY_FORMAT}/decided-actual.bin");
    }
    for format in super::BODY_FORMATS
        .into_iter()
        .filter(|format| *format != BODY_FORMAT)
    {
        let file = data.join(format!("v{format}")).join("decided.bin");
        let bytes = std::fs::read(&file).unwrap();
        let read = super::decode(Decided::decode(&bytes[..]).unwrap());
        super::finish(read.unwrap()).unwrap();
    }
    let read = super::decode(Decided::decode(&expected[..]).unwrap()).unwrap();
    let (stored, parts) = super::finish(read).unwrap();
    assert_eq!(&stored, item);
    assert_eq!(parts.vid_common, Some(VidCommon::V2(common)));
    let state = parts.state.unwrap();
    assert_eq!(state.frontier, Some(frontier));
    assert_eq!(state.chain_config, ChainConfig::default());
    let account = RewardAccountV2(Address::repeat_byte(7));
    assert_eq!(
        state.reward_changes,
        vec![(account, RewardAmount(U256::from(9)))]
    );
}

/// The entries consensus nodes send, in every body format this service reads, are read.
///
/// The consensus node's own reference test writes them to its
/// `data/decide-log/v<format>/decided_entry.bin` from a decide log entry with every part present.
#[test]
fn reads_the_entries_consensus_nodes_send() {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../consensus-node/data/decide-log");
    for format in super::BODY_FORMATS {
        let file = data.join(format!("v{format}")).join("decided_entry.bin");
        let bytes = std::fs::read(&file).unwrap();
        let read = super::decode(Decided::decode(&bytes[..]).unwrap()).unwrap();
        let (_, parts) = super::finish(read).unwrap();
        assert!(parts.cert2.is_some(), "{}", file.display());
        assert!(parts.state_cert.is_some(), "{}", file.display());
        assert!(parts.vid_common.is_some(), "{}", file.display());
        assert!(parts.state.is_some(), "{}", file.display());
    }
}

/// A decide log and payload stream that send what the test gives them to their first
/// subscription and connection, and record what was acknowledged.
#[derive(Default)]
struct FakeLog {
    entries: Mutex<Option<UnboundedReceiver<Event>>>,
    offers: Mutex<Option<UnboundedReceiver<(PayloadHead, Bytes)>>>,
    acked: Mutex<Vec<(u64, u64)>>,
    acked_payloads: Mutex<Vec<(u64, Bytes)>>,

    /// How many connections to the payload stream were opened.
    payload_streams: AtomicUsize,
    events_until: Mutex<Vec<Option<u64>>>,
}

impl FakeLog {
    /// The log, and where to send what its first subscription to entries and its first
    /// connection for payloads get.
    fn new() -> (
        Arc<Self>,
        UnboundedSender<Event>,
        UnboundedSender<(PayloadHead, Bytes)>,
    ) {
        let (entries, entries_rx) = unbounded();
        let (offers, offers_rx) = unbounded();
        let log = Self {
            entries: Mutex::new(Some(entries_rx)),
            offers: Mutex::new(Some(offers_rx)),
            ..Default::default()
        };
        (Arc::new(log), entries, offers)
    }

    fn acked(&self) -> Vec<(u64, u64)> {
        self.acked.lock().unwrap().clone()
    }

    fn acked_payloads(&self) -> Vec<(u64, Bytes)> {
        self.acked_payloads.lock().unwrap().clone()
    }

    /// Sends `socket` the payloads the test offers, if it is the first connection, and records
    /// its acknowledgements, until it closes.
    async fn take_payloads(&self, socket: TcpStream) {
        let (mut reader, mut writer) = socket.into_split();
        let offers = self.offers.lock().unwrap().take();
        let send = async {
            if let Some(mut offers) = offers {
                while let Some((head, payload)) = offers.next().await {
                    if write_payload(&mut writer, &head, &payload).await.is_err() {
                        break;
                    }
                }
            }
            std::future::pending::<()>().await
        };
        let acks = async {
            while let Ok(Some(ack)) = read_frame::<PayloadAck>(&mut reader).await {
                let mut acked = self.acked_payloads.lock().unwrap();
                acked.push((ack.view, ack.payload_commitment));
            }
        };
        tokio::select! {
            () = send => {},
            () = acks => {},
        }
    }
}

#[tonic::async_trait]
impl DecideLog for FakeLog {
    type SubscribeStream = BoxStream<'static, Result<SubscribeResponse, Status>>;

    async fn subscribe(
        &self,
        request: Request<SubscribeRequest>,
    ) -> Result<Response<Self::SubscribeStream>, Status> {
        let events_until = request.into_inner().events_until;
        self.events_until.lock().unwrap().push(events_until);
        let taken = self.entries.lock().unwrap().take();
        let events = match taken {
            Some(events) => events.boxed(),
            None => stream::pending().boxed(),
        };
        let responses = events.map(|event| Ok(SubscribeResponse { event: Some(event) }));
        Ok(Response::new(responses.boxed()))
    }

    async fn ack(&self, request: Request<AckRequest>) -> Result<Response<AckResponse>, Status> {
        let ranges = request.into_inner().ranges;
        let mut acked = self.acked.lock().unwrap();
        acked.extend(ranges.into_iter().map(|range| (range.start, range.end)));
        Ok(Response::new(AckResponse {}))
    }
}

/// A store in memory that ingests entries and payloads from `log`.
async fn ingesting(log: &Arc<FakeLog>) -> LocalStore {
    let addr = serve(log).await;
    let payloads_addr = serve_payloads(log).await;
    let store = memory_store(None);
    let ingesting = store.clone();
    tokio::spawn(async move { super::run(addr, &ingesting).await });
    let taking = store.clone();
    tokio::spawn(async move { payloads::run(payloads_addr, &taking, None).await });
    store
}

/// Why ingesting from `log` into `store` stopped.
async fn stopped(log: &Arc<FakeLog>, store: &LocalStore) -> anyhow::Error {
    let addr = serve(log).await;
    timeout(Duration::from_secs(10), super::run(addr, store))
        .await
        .expect("ingesting stops")
}

async fn serve(log: &Arc<FakeLog>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(
        Server::builder()
            .add_service(DecideLogServer::from_arc(log.clone()))
            .serve_with_incoming(TcpIncoming::from(listener)),
    );
    addr
}

/// Waits until `check` holds.
async fn eventually(mut check: impl AsyncFnMut() -> bool) {
    let waited = timeout(Duration::from_secs(10), async {
        while !check().await {
            sleep(Duration::from_millis(10)).await;
        }
    });
    waited.await.expect("the condition holds in time");
}

fn start(finality_views: u64, newest_view: u64) -> Event {
    Event::Start(Start {
        earliest_height: Some(0),
        body_format: BODY_FORMAT,
        finality_views,
        newest_view,
    })
}

/// The decided entry of `item`, with the state after it, if given.
fn entry(item: &Item, state: Option<State>) -> Event {
    let proposal = &item.proposal;
    Event::Decided(Decided {
        height: proposal.height(),
        view: *proposal.view_number(),
        epoch: 0,
        block_hash: wire::encode(&proposal.commit()).unwrap(),
        parent_hash: wire::encode(&proposal.parent_commitment()).unwrap(),
        payload_commitment: wire::encode(&proposal.payload_commitment()).unwrap(),
        body: Some(Body {
            format: BODY_FORMAT,
            proposal: Some(body::Proposal::Leaf2(wire::encode(proposal).unwrap())),
            cert1: Some(body::Cert1::Certificate1(
                wire::encode(&item.cert1).unwrap(),
            )),
            cert2: None,
            vid_common: None,
            state_cert: None,
            state,
        }),
    })
}

/// The first `n` blocks of a chain from genesis, the block at each height decided in the view of
/// that number, and each certified.
async fn chain(n: u64) -> Vec<Item> {
    let genesis = genesis().await;
    let mut items: Vec<Item> = Vec::new();
    for height in 0..n {
        let proposal = match items.last() {
            None => genesis.proposal.clone(),
            Some(parent) => {
                let mut header = genesis.proposal.block_header().clone();
                *header.height_mut() = height;
                *header.payload_commitment_mut() = payload_commitment(height);
                Leaf2::from_quorum_proposal(&QuorumProposalWrapper {
                    proposal: QuorumProposal2 {
                        block_header: header,
                        view_number: ViewNumber::new(height),
                        epoch: None,
                        justify_qc: parent.cert1.clone(),
                        next_epoch_justify_qc: None,
                        upgrade_certificate: None,
                        view_change_evidence: None,
                        next_drb_result: None,
                        state_cert: None,
                    },
                })
            },
        };
        let mut cert1 = genesis.cert1.clone();
        cert1.data.leaf_commit = proposal.commit();
        cert1.data.block_number = Some(height);
        cert1.view_number = ViewNumber::new(height);
        items.push(Item { proposal, cert1 });
    }
    items
}

/// The payload stream of `log`, served on a port of its own.
async fn serve_payloads(log: &Arc<FakeLog>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let log = log.clone();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            log.payload_streams.fetch_add(1, Ordering::SeqCst);
            let log = log.clone();
            tokio::spawn(async move { log.take_payloads(socket).await });
        }
    });
    addr
}
