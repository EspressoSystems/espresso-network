use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddr},
    sync::Mutex,
    time::Duration,
};

use alloy::primitives::{Address, U256};
use committable::{Commitment, Committable};
use consensus_api::{
    DecideLogClient,
    proto::{
        BlocksFrontier, HeightRange, RewardBalance, State, blocks_frontier, body,
        payload_offer::Event as OfferEvent, stake_table::Table, state,
    },
};
use espresso_types::{
    v0_3::{RewardAmount, StakeTableEvent},
    v0_4::RewardAccountV2,
};
use futures::StreamExt;
use hotshot_example_types::node_types::TestTypes;
use hotshot_new_protocol::storage::ConsensusStorage;
use hotshot_types::{
    data::{EpochNumber, Leaf2},
    simple_certificate::Certificate1,
};
use tokio::time::timeout;
use tonic::transport::{Channel, Server};

use super::*;
use crate::{
    payloads::commitment,
    writer::tests::{chain, service_record, settle, writer},
};

/// A source over entries held in memory.
struct MemSource {
    entries: Mutex<BTreeMap<u64, Decided>>,
    changes: watch::Sender<u64>,
    acked: Mutex<Vec<Range<u64>>>,
    stake_tables: Mutex<BTreeMap<u64, Bytes>>,
    memberships: Mutex<BTreeMap<u64, Bytes>>,
    records: Mutex<BTreeMap<u64, Vec<Bytes>>>,
    events: Mutex<membership::StakeEvents>,
}

impl MemSource {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::default(),
            changes: watch::channel(0).0,
            acked: Mutex::default(),
            stake_tables: Mutex::default(),
            memberships: Mutex::default(),
            records: Mutex::default(),
            events: Mutex::default(),
        })
    }

    fn hold_events(&self, until: u64, events: Vec<(EventKey, StakeTableEvent)>) {
        let mut held = self.events.lock().unwrap();
        held.until = Some(until);
        held.events = events;
    }

    fn decide(&self, height: u64) {
        self.entries.lock().unwrap().insert(height, entry(height));
        self.changes.send_modify(|n| *n += 1);
    }
}

#[async_trait]
impl Source for MemSource {
    async fn decided(&self, from: u64, limit: usize) -> anyhow::Result<Vec<Decided>> {
        Ok(self
            .entries
            .lock()
            .unwrap()
            .range(from..)
            .take(limit)
            .map(|(_, e)| e.clone())
            .collect())
    }

    async fn earliest(&self) -> anyhow::Result<Option<u64>> {
        Ok(self.entries.lock().unwrap().keys().next().copied())
    }

    fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    async fn ack(&self, ranges: Vec<Range<u64>>) -> anyhow::Result<()> {
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|height, _| !ranges.iter().any(|range| range.contains(height)));
        self.acked.lock().unwrap().extend(ranges);
        Ok(())
    }

    async fn stake_table(&self, epoch: u64) -> anyhow::Result<Option<StakeTable>> {
        let table = self.stake_tables.lock().unwrap().get(&epoch).cloned();
        let membership = self.memberships.lock().unwrap().get(&epoch).cloned();
        Ok(table.map(|table| StakeTable {
            epoch,
            table: Some(Table::PeerConfigs(table)),
            membership: membership.unwrap_or_default(),
        }))
    }

    async fn service_records(&self, epoch: u64) -> anyhow::Result<Vec<Bytes>> {
        Ok(self
            .records
            .lock()
            .unwrap()
            .get(&epoch)
            .cloned()
            .unwrap_or_default())
    }

    async fn stake_events(
        &self,
        from: EventKey,
        limit: usize,
    ) -> anyhow::Result<membership::StakeEvents> {
        let held = self.events.lock().unwrap();
        let until = held.until;
        let mut page = membership::StakeEvents::default();
        page.until = until;
        page.events = held
            .events
            .iter()
            .filter(|(key, _)| *key >= from && until.is_some_and(|until| key.0 <= until))
            .take(limit)
            .cloned()
            .collect();
        Ok(page)
    }
}

/// An L1 event at `key`.
fn stake_event(key: EventKey) -> (EventKey, StakeTableEvent) {
    let validator = alloy::primitives::Address::with_last_byte((key.0 + key.1) as u8);
    let exit = hotshot_contract_adapter::sol_types::StakeTableV3::ValidatorExit { validator };
    (key, StakeTableEvent::Deregister(exit))
}

/// The events and mark of the next `StakeEvents` of `stream`.
async fn next_events(
    stream: &mut tonic::Streaming<SubscribeResponse>,
) -> (u64, Vec<(EventKey, StakeTableEvent)>) {
    loop {
        if let Some(Event::StakeEvents(sent)) = next_event(stream).await {
            return (sent.until, serde_json::from_slice(&sent.events).unwrap());
        }
    }
}

fn entry(height: u64) -> Decided {
    Decided {
        height,
        view: height + 10,
        ..Default::default()
    }
}

/// Serves `source` and `payloads` on a port of its own, and connects to it.
async fn serve<S: Source>(source: Arc<S>, payloads: PayloadQueue) -> DecideLogClient<Channel> {
    let (service, dispatcher) = service(source, payloads);
    serve_service(DecideLogServer::new(service), dispatcher).await
}

async fn serve_service(
    service: DecideLogServer<impl DecideLog>,
    dispatcher: impl Future<Output = ()> + Send + 'static,
) -> DecideLogClient<Channel> {
    let port = test_utils::reserve_tcp_port().unwrap();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    tokio::spawn(dispatcher);
    tokio::spawn(Server::builder().add_service(service).serve(addr));
    for _ in 0..100 {
        if let Ok(client) = DecideLogClient::connect(format!("http://{addr}")).await {
            return client;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("server did not start");
}

/// A subscription, past its `Start`, which names `earliest`.
async fn subscribe(
    client: &mut DecideLogClient<Channel>,
    earliest: Option<u64>,
) -> tonic::Streaming<SubscribeResponse> {
    subscribe_with(client, earliest, None).await
}

/// A subscription of a subscriber holding every L1 event up to `events_until`, past its `Start`,
/// which names `earliest`.
async fn subscribe_with(
    client: &mut DecideLogClient<Channel>,
    earliest: Option<u64>,
    events_until: Option<u64>,
) -> tonic::Streaming<SubscribeResponse> {
    let mut stream = client
        .subscribe(SubscribeRequest { events_until })
        .await
        .unwrap()
        .into_inner();
    let Some(Event::Start(start)) = next_event(&mut stream).await else {
        panic!("a subscription starts with Start");
    };
    assert_eq!(start.earliest_height, earliest);
    assert_eq!(start.body_format, BODY_FORMAT);
    assert_eq!(start.finality_views, FINALITY_VIEWS);
    stream
}

/// Whether the stream sends nothing but progress for a moment.
async fn quiet(stream: &mut tonic::Streaming<SubscribeResponse>) -> bool {
    loop {
        match timeout(Duration::from_millis(200), any_event(stream)).await {
            Err(_) => return true,
            Ok(Some(Event::Progress(_))) => continue,
            Ok(_) => return false,
        }
    }
}

/// The next event other than progress.
async fn next_event(stream: &mut tonic::Streaming<SubscribeResponse>) -> Option<Event> {
    loop {
        let event = timeout(Duration::from_secs(5), any_event(stream))
            .await
            .expect("an event");
        if !matches!(event, Some(Event::Progress(_))) {
            return event;
        }
    }
}

async fn any_event(stream: &mut tonic::Streaming<SubscribeResponse>) -> Option<Event> {
    stream.next().await.map(|r| r.unwrap().event.unwrap())
}

#[tokio::test]
async fn subscribe_delivers_stored_then_new_entries() {
    let source = MemSource::new();
    source.decide(0);
    source.decide(1);
    let mut client = serve(source.clone(), PayloadQueue::new().0).await;

    let mut stream = subscribe(&mut client, Some(0)).await;
    for height in [0, 1] {
        assert_eq!(
            next_event(&mut stream).await,
            Some(Event::Decided(entry(height)))
        );
    }

    source.decide(2);
    assert_eq!(
        next_event(&mut stream).await,
        Some(Event::Decided(entry(2)))
    );
}

#[tokio::test]
async fn starts_with_the_earliest_entry() {
    let source = MemSource::new();
    source.decide(5);
    let mut client = serve(source, PayloadQueue::new().0).await;

    let mut stream = subscribe(&mut client, Some(5)).await;
    assert_eq!(
        next_event(&mut stream).await,
        Some(Event::Decided(entry(5)))
    );
}

#[tokio::test]
async fn ack_reaches_the_source() {
    let source = MemSource::new();
    source.decide(0);
    source.decide(1);
    let mut client = serve(source.clone(), PayloadQueue::new().0).await;

    source.decide(2);
    source.decide(3);
    let ranges = [0..1, 2..3].map(|range| HeightRange {
        start: range.start,
        end: range.end,
    });
    client
        .ack(AckRequest {
            ranges: ranges.to_vec(),
        })
        .await
        .unwrap();
    assert_eq!(*source.acked.lock().unwrap(), vec![0..1, 2..3]);
    let left: Vec<u64> = source.entries.lock().unwrap().keys().copied().collect();
    assert_eq!(left, vec![1, 3]);
}

/// A height decided after later ones arrives when it is decided.
#[tokio::test]
async fn a_late_entry_fills_its_height() {
    let source = MemSource::new();
    source.decide(3);
    source.decide(5);
    let mut client = serve(source.clone(), PayloadQueue::new().0).await;
    let mut stream = subscribe(&mut client, Some(3)).await;
    for height in [3, 5] {
        let Some(Event::Decided(decided)) = next_event(&mut stream).await else {
            panic!("expected the entry at {height}");
        };
        assert_eq!(decided.height, height);
    }

    source.decide(4);
    let Some(Event::Decided(decided)) = next_event(&mut stream).await else {
        panic!("expected the late entry");
    };
    assert_eq!(decided.height, 4);
}

/// A height before the earliest entry kept can still be decided late, and is sent then.
#[tokio::test]
async fn a_late_entry_before_the_earliest_is_sent() {
    let source = MemSource::new();
    source.decide(11);
    let mut client = serve(source.clone(), PayloadQueue::new().0).await;
    let mut stream = subscribe(&mut client, Some(11)).await;
    assert_eq!(
        next_event(&mut stream).await,
        Some(Event::Decided(entry(11)))
    );

    source.decide(10);
    assert_eq!(
        next_event(&mut stream).await,
        Some(Event::Decided(entry(10)))
    );
}

/// Nothing fills a height once it is `FINALITY_VIEWS` behind the newest.
#[tokio::test]
async fn final_heights_get_nothing_late() {
    let source = MemSource::new();
    source.decide(3);
    source.decide(5);
    let mut client = serve(source.clone(), PayloadQueue::new().0).await;
    let mut stream = subscribe(&mut client, Some(3)).await;
    for _ in 0..2 {
        next_event(&mut stream).await.expect("an entry");
    }
    // Views are heights plus ten, so this entry makes both heights before final.
    let newest = 5 + FINALITY_VIEWS;
    source.decide(newest);
    let Some(Event::Decided(decided)) = next_event(&mut stream).await else {
        panic!("expected the newest entry");
    };
    assert_eq!(decided.height, newest);

    source.decide(4);
    assert!(quiet(&mut stream).await, "a final height gets nothing");
}

/// A stake table is sent again once the membership stored with it changes, which membership
/// stores an epoch after its table, and not again while it stays the same.
#[tokio::test]
async fn a_stake_table_follows_its_membership() {
    let source = MemSource::new();
    source
        .stake_tables
        .lock()
        .unwrap()
        .insert(3, Bytes::from_static(b"t3"));
    let mut decided = entry(0);
    decided.epoch = 3;
    source.entries.lock().unwrap().insert(0, decided.clone());
    let mut client = serve(source.clone(), PayloadQueue::new().0).await;
    let mut stream = subscribe(&mut client, Some(0)).await;
    assert_eq!(next_event(&mut stream).await, Some(Event::Decided(decided)));
    let stake_table = |membership: &'static [u8]| {
        Some(Event::StakeTable(StakeTable {
            epoch: 3,
            table: Some(Table::PeerConfigs(Bytes::from_static(b"t3"))),
            membership: Bytes::from_static(membership),
        }))
    };
    assert_eq!(next_event(&mut stream).await, stake_table(b""));

    source
        .memberships
        .lock()
        .unwrap()
        .insert(3, Bytes::from_static(b"m3"));
    // The table may come before or after the entry that follows the change.
    tokio::time::sleep(MEMBERSHIP_INTERVAL).await;
    let mut next = entry(1);
    next.epoch = 3;
    source.entries.lock().unwrap().insert(1, next);
    source.changes.send_modify(|n| *n += 1);
    let events = [next_event(&mut stream).await, next_event(&mut stream).await];
    assert!(events.contains(&stake_table(b"m3")), "{events:?}");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Some(Event::Decided(d)) if d.height == 1))
    );

    tokio::time::sleep(MEMBERSHIP_INTERVAL).await;
    let mut next = entry(2);
    next.epoch = 3;
    source.entries.lock().unwrap().insert(2, next);
    source.changes.send_modify(|n| *n += 1);
    let decided = next_event(&mut stream).await;
    assert!(matches!(decided, Some(Event::Decided(d)) if d.height == 2));
    assert!(
        quiet(&mut stream).await,
        "the same membership is not sent again"
    );
}

/// After the entries, the stream sends the stake tables of their epochs up to two after the
/// newest, as the node has them, and the records of the newest epoch, again once there are more.
#[tokio::test]
async fn stake_tables_and_records_follow_the_entries() {
    let source = MemSource::new();
    source.stake_tables.lock().unwrap().extend([
        (2, Bytes::from_static(b"t2")),
        (3, Bytes::from_static(b"t3")),
        (5, Bytes::from_static(b"t5")),
        (6, Bytes::from_static(b"t6")),
    ]);
    source
        .records
        .lock()
        .unwrap()
        .insert(3, vec![Bytes::from_static(b"a3")]);
    let mut decided = entry(0);
    decided.epoch = 3;
    source.entries.lock().unwrap().insert(0, decided.clone());
    let mut client = serve(source.clone(), PayloadQueue::new().0).await;

    let mut stream = subscribe(&mut client, Some(0)).await;
    assert_eq!(next_event(&mut stream).await, Some(Event::Decided(decided)));
    let stake_table = |epoch, table: &'static [u8]| {
        Some(Event::StakeTable(StakeTable {
            epoch,
            table: Some(Table::PeerConfigs(Bytes::from_static(table))),
            membership: Bytes::new(),
        }))
    };
    assert_eq!(next_event(&mut stream).await, stake_table(3, b"t3"));
    assert_eq!(next_event(&mut stream).await, stake_table(5, b"t5"));
    assert_eq!(
        next_event(&mut stream).await,
        Some(Event::ServiceRecords(ServiceRecords {
            epoch: 3,
            records: vec![Bytes::from_static(b"a3")],
        }))
    );

    // A stake table built later, and more records, follow with the next change.
    source
        .stake_tables
        .lock()
        .unwrap()
        .insert(4, Bytes::from_static(b"t4"));
    source
        .records
        .lock()
        .unwrap()
        .get_mut(&3)
        .unwrap()
        .push(Bytes::from_static(b"b3"));
    tokio::time::sleep(RECORDS_INTERVAL).await;
    let mut next = entry(1);
    next.epoch = 3;
    source.entries.lock().unwrap().insert(1, next);
    source.changes.send_modify(|n| *n += 1);
    let mut events = Vec::new();
    for _ in 0..3 {
        events.push(next_event(&mut stream).await);
    }
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Some(Event::Decided(d)) if d.height == 1))
    );
    assert!(events.contains(&stake_table(4, b"t4")));
    assert!(events.contains(&Some(Event::ServiceRecords(ServiceRecords {
        epoch: 3,
        records: vec![Bytes::from_static(b"a3"), Bytes::from_static(b"b3")],
    }))));
}

/// A subscription gets the L1 events after those its subscriber holds, and later those the node
/// learns of.
#[tokio::test]
async fn events_follow_the_subscribers_mark() {
    let source = MemSource::new();
    source.hold_events(5, (1..=5).map(|b| stake_event((b, 0))).collect());
    source.decide(0);
    let mut client = serve(source.clone(), PayloadQueue::new().0).await;
    let mut stream = subscribe_with(&mut client, Some(0), Some(2)).await;
    let expected: Vec<_> = (3..=5).map(|b| stake_event((b, 0))).collect();
    assert_eq!(next_events(&mut stream).await, (5, expected));

    {
        let mut events = source.events.lock().unwrap();
        events.until = Some(7);
        events.events.push(stake_event((6, 0)));
    }
    // The feed looks for events after an entry, at most every `EVENTS_INTERVAL`.
    tokio::time::sleep(EVENTS_INTERVAL).await;
    source.decide(1);
    assert_eq!(
        next_events(&mut stream).await,
        (7, vec![stake_event((6, 0))])
    );
}

/// Events come in pages of at most [`EVENTS_PAGE`] events and about [`EVENTS_BYTES`] bytes, and
/// a page after which more follow claims only the blocks before its last, whose other events may
/// follow.
#[tokio::test]
async fn events_come_in_pages() {
    let source = MemSource::new();
    let mut all: Vec<_> = (0..=EVENTS_PAGE as u64)
        .map(|i| stake_event((1, i)))
        .collect();
    all.extend((0..300).map(|i| stake_event((2, i))));
    all.push(stake_event((3, 0)));
    source.hold_events(3, all.clone());
    source.decide(0);
    let mut client = serve(source.clone(), PayloadQueue::new().0).await;
    let mut stream = subscribe(&mut client, Some(0)).await;
    let mut sent = Vec::new();
    loop {
        let (until, page) = next_events(&mut stream).await;
        let size = serde_json::to_vec(&page).unwrap().len();
        assert!(page.len() <= EVENTS_PAGE && size <= 2 * EVENTS_BYTES);
        sent.extend(page);
        if until == 3 {
            break;
        }
        let last = sent.last().unwrap().0.0;
        assert_eq!(until, last - 1);
    }
    assert_eq!(sent, all);
}

/// Each entry goes to one of the subscriptions, and what a subscription was sent goes to another
/// when it ends before the entries are freed.
#[tokio::test]
async fn subscriptions_share_the_entries() {
    let source = MemSource::new();
    let mut client = serve(source.clone(), PayloadQueue::new().0).await;
    let mut first = subscribe(&mut client, None).await;
    for height in 0..4 {
        source.decide(height);
    }
    for height in 0..4 {
        assert_eq!(
            next_event(&mut first).await,
            Some(Event::Decided(entry(height)))
        );
    }
    let mut second = subscribe(&mut client, Some(0)).await;
    assert!(quiet(&mut second).await, "the entries went to the first");

    // Entries 0 and 1 are freed; the others go to the second once the first ends.
    source.ack(std::iter::once(0..2).collect()).await.unwrap();
    drop(first);
    for height in 2..4 {
        assert_eq!(
            next_event(&mut second).await,
            Some(Event::Decided(entry(height)))
        );
    }

    // New entries go to whichever subscription asks; with one left, all go to it.
    source.decide(4);
    assert_eq!(
        next_event(&mut second).await,
        Some(Event::Decided(entry(4)))
    );
}

/// Every subscription learns the view of the newest decide.
#[tokio::test]
async fn progress_reaches_every_subscription() {
    let source = MemSource::new();
    let mut client = serve(source.clone(), PayloadQueue::new().0).await;
    let mut streams = [
        subscribe(&mut client, None).await,
        subscribe(&mut client, None).await,
    ];
    source.decide(7);
    for stream in &mut streams {
        loop {
            let event = timeout(Duration::from_secs(5), any_event(stream))
                .await
                .expect("an event");
            if let Some(Event::Progress(progress)) = event {
                assert_eq!(progress.newest_view, entry(7).view);
                break;
            }
        }
    }
}

/// Payloads go to one subscription each, a store's acknowledgement reaches the writer, and a
/// payload not acknowledged before its subscription ends goes to another.
#[tokio::test]
async fn payloads_are_taken_and_acknowledged() {
    let (payloads, mut acks) = PayloadQueue::new();
    let mut client = serve(MemSource::new(), payloads.clone()).await;
    let offer = |view: u64| Offer {
        view: ViewNumber::new(view),
        commitment: commitment(view as u8),
        ns_table: Bytes::from_static(b"ns"),
        payload: Bytes::from(vec![view as u8; 10]),
    };
    let encoded = |view: u64| {
        Bytes::from(bincode::serialize(&VidCommitment::V2(commitment(view as u8))).unwrap())
    };
    async fn next_offer(stream: &mut tonic::Streaming<PayloadOffer>) -> OfferEvent {
        timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("an offer")
            .unwrap()
            .unwrap()
            .event
            .unwrap()
    }
    async fn take(stream: &mut tonic::Streaming<PayloadOffer>) -> (PayloadHead, Vec<u8>) {
        let OfferEvent::Head(head) = next_offer(stream).await else {
            panic!("expected a head");
        };
        let mut data = Vec::new();
        while (data.len() as u64) < head.size {
            let OfferEvent::Chunk(chunk) = next_offer(stream).await else {
                panic!("expected a chunk");
            };
            data.extend_from_slice(&chunk.data);
        }
        (head, data)
    }

    let mut first = client
        .take_payloads(TakePayloadsRequest {})
        .await
        .unwrap()
        .into_inner();
    payloads.offer(offer(1));
    let (head, data) = take(&mut first).await;
    assert_eq!((head.view, &head.payload_commitment), (1, &encoded(1)));
    assert_eq!(head.ns_table, Bytes::from_static(b"ns"));
    assert_eq!(data, vec![1; 10]);
    client
        .ack_payload(AckPayloadRequest {
            view: 1,
            payload_commitment: encoded(1),
        })
        .await
        .unwrap();
    assert_eq!(acks.recv().await, Some((ViewNumber::new(1), commitment(1))));

    // The first subscription takes the next one and ends without acknowledging it.
    payloads.offer(offer(2));
    let (head, _) = take(&mut first).await;
    assert_eq!(head.view, 2);
    let mut second = client
        .take_payloads(TakePayloadsRequest {})
        .await
        .unwrap()
        .into_inner();
    drop(first);
    let (head, data) = take(&mut second).await;
    assert_eq!((head.view, data), (2, vec![2; 10]));
}

/// The bytes of the entry the node sends of a decide log entry with every part present.
///
/// Store services of other versions read them, so they must not change: a change adds fields or
/// types, which leaves these bytes readable, and needs a new file rather than an edited one.
/// `data/decide-log/v<format>/decided_entry.bin` holds them in the body format the node writes;
/// the files of the other formats store services read stay, and store services check that they
/// read them. A release that adds reading a format adds its file, as the later release that
/// writes the format will send it. On a mismatch the test writes the bytes it got to
/// `data/decide-log/v<format>/decided_entry-actual.bin`.
#[tokio::test]
async fn a_sent_entry_does_not_change() {
    use prost::Message;

    let entry = source::entry(crate::store::tests::decided().await, 100).unwrap();
    let actual = entry.encode_to_vec();
    let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("data/decide-log")
        .join(format!("v{BODY_FORMAT}"));
    let expected = std::fs::read(data.join("decided_entry.bin")).unwrap_or_default();
    if actual != expected {
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("decided_entry-actual.bin"), &actual).unwrap();
        panic!("changed; see data/decide-log/v{BODY_FORMAT}/decided_entry-actual.bin");
    }
}

/// An entry carries the state of its leaf as it was stored, each part tagged with its type and
/// the reward changes as balances, and no state if none was or it does not decode.
#[test]
fn an_entry_carries_the_state_of_its_leaf() {
    let block = &chain(1)[0];
    let account = RewardAccountV2(Address::repeat_byte(7));
    let changes = vec![(account, RewardAmount(U256::from(9)))];
    let state = crate::store::StateChange {
        frontier: vec![1],
        chain_config: vec![2],
        reward_changes: bincode::serialize(&changes).unwrap(),
    };
    let decided = |state| crate::store::Decided {
        leaf: block.leaf.clone(),
        cert1: block.cert1.clone(),
        cert2: None,
        vid_common: None,
        state_cert: None,
        state,
    };

    let entry = source::entry(decided(Some(state)), 100).unwrap();
    assert_eq!(
        entry.body.unwrap().state,
        Some(State {
            frontier: Some(BlocksFrontier {
                frontier: Some(blocks_frontier::Frontier::BlocksFrontier(
                    Bytes::from_static(&[1])
                )),
            }),
            config: Some(state::Config::ChainConfig(Bytes::from_static(&[2]))),
            reward_changes: vec![RewardBalance {
                account: Bytes::copy_from_slice(&[7; 20]),
                amount: Bytes::copy_from_slice(&U256::from(9).to_be_bytes::<32>()),
            }],
        })
    );
    let entry = source::entry(decided(None), 100).unwrap();
    assert_eq!(entry.body.unwrap().state, None);
    let garbled = crate::store::StateChange {
        reward_changes: vec![0xff],
        ..Default::default()
    };
    let entry = source::entry(decided(Some(garbled)), 100).unwrap();
    assert_eq!(entry.body.unwrap().state, None);
}

/// The service over a node's store sends its entries in the form stores read: the leaf and the
/// certificates bincode-encoded, with the block's hashes beside them. A store's acknowledgement
/// deletes the entries through the writer, and the records of the entries' epoch follow them.
#[tokio::test]
async fn serves_the_store_as_stores_read_it() {
    struct NoStakeTables;

    #[async_trait]
    impl StakeTables for NoStakeTables {
        async fn stake_table(&self, _: EpochNumber) -> anyhow::Result<Option<StakeTable>> {
            Ok(None)
        }

        async fn events(&self, _: EventKey, _: usize) -> anyhow::Result<membership::StakeEvents> {
            Ok(Default::default())
        }
    }

    let (mut writer, store) = writer();
    let blocks = chain(2);
    let record = service_record(0, 1, 1);
    writer.append_service_record(&record);
    for block in &blocks {
        writer.append_decided(
            std::slice::from_ref(&block.leaf),
            &block.cert1,
            None,
            &[None],
            &[None],
        );
    }
    settle(&mut writer).await;
    let (service, dispatcher) = server(
        store.clone(),
        100,
        Arc::new(NoStakeTables),
        PayloadQueue::new().0,
    );
    let mut client = serve_service(service, dispatcher).await;
    // The writer runs as in a node, applying what the service writes through it.
    tokio::spawn(async move {
        loop {
            writer.next().await.expect("the writer works");
        }
    });

    // The records of the entries' epoch follow the first entry.
    let mut stream = subscribe(&mut client, Some(1)).await;
    let mut entries = Vec::new();
    let mut records = Vec::new();
    while entries.len() < blocks.len() || records.is_empty() {
        match next_event(&mut stream).await {
            Some(Event::Decided(entry)) => entries.push(entry),
            Some(Event::ServiceRecords(sent)) => records.push(sent),
            event => panic!("unexpected {event:?}"),
        }
    }
    assert_eq!(
        records,
        [ServiceRecords {
            epoch: 1,
            records: vec![record.encode()],
        }]
    );
    for (entry, block) in entries.into_iter().zip(&blocks) {
        assert_eq!(entry.height, block.leaf.height());
        assert_eq!(entry.view, *block.leaf.view_number());
        assert_eq!(entry.epoch, 1);
        let hash: Commitment<Leaf2<TestTypes>> = bincode::deserialize(&entry.block_hash).unwrap();
        assert_eq!(hash, block.leaf.commit());
        let parent: Commitment<Leaf2<TestTypes>> =
            bincode::deserialize(&entry.parent_hash).unwrap();
        assert_eq!(parent, block.leaf.parent_commitment());
        let payload: VidCommitment = bincode::deserialize(&entry.payload_commitment).unwrap();
        assert_eq!(payload, block.leaf.payload_commitment());
        let body = entry.body.unwrap();
        let Some(body::Proposal::Leaf2(leaf)) = body.proposal else {
            panic!("a proposal of another type");
        };
        let leaf: Leaf2<TestTypes> = bincode::deserialize(&leaf).unwrap();
        assert_eq!(leaf, block.leaf);
        let Some(body::Cert1::Certificate1(cert1)) = body.cert1 else {
            panic!("a certificate of another type");
        };
        let cert1: Certificate1<TestTypes> = bincode::deserialize(&cert1).unwrap();
        assert_eq!(cert1, block.cert1);
        assert!(body.cert2.is_none() && body.vid_common.is_none());
    }

    client
        .ack(AckRequest {
            ranges: vec![HeightRange { start: 1, end: 2 }],
        })
        .await
        .unwrap();
    assert_eq!(store.earliest_decided().unwrap(), Some(2));
}
