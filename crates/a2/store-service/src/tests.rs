//! A client of the store service reads and writes as the store it serves.

use std::{
    collections::HashSet,
    ops::Range,
    sync::Arc,
    time::{Duration, SystemTime},
};

use alloy::primitives::Address;
use bytes::Bytes;
use committable::{Commitment, Committable};
use consensus_store::mem::MemStore;
use espresso_types::{
    ChainConfig, FeeAccount, FeeAmount, Leaf2, NamespaceId, NodeState, ValidatedState,
    v0_3::{RewardAmount, StakeTableEvent},
    v0_4::RewardAccountV2,
};
use futures::{StreamExt, TryStreamExt, stream};
use hotshot_contract_adapter::sol_types::StakeTableV3;
use hotshot_types::{
    PeerConfig,
    data::{BlockNumber, EpochNumber, VidCommitment},
    drb::DrbInput,
    simple_certificate::{LightClientStateUpdateCertificateV2, QuorumCertificate2},
    traits::{block_contents::BlockHeader, signature_key::SchemeId},
};
use membership::{Checkpoint, CheckpointMoved, EpochMembership, MembershipStore};
use object_store::memory::InMemory;
use store_api::{
    BlockState, Bounds, HeightTotals, Item, Lookup, Missing, Order, Part, Parts, PayloadIndex,
    PayloadInfo, PayloadSource, PayloadStatus, RANGE_LIMIT, RemoteStore, RewardWrite, StateRow,
    Store, StoredRewards, Totals, TransactionLocation, TransactionPlace, TransactionRank, proto,
    wire::{CHUNK_SIZE, MAX_MESSAGE_SIZE},
};
use tokio::{
    net::{TcpListener, TcpSocket},
    time::{sleep, timeout},
};
use tonic::{
    Code,
    transport::{Server, server::TcpIncoming},
};
use versions::{NEW_PROTOCOL_VERSION, Upgrade};

use crate::{
    LocalStore,
    chain::ChainStore,
    epochs::EpochStore,
    payload::{Objects, PayloadStore},
    server,
    state::StateStore,
};

/// A block saved through the client reads back the same through both.
#[tokio::test]
async fn a_block_reads_back_as_written() {
    let (local, remote, _) = serve(memory_store(None)).await;
    let item = genesis().await;
    let total = Totals {
        transactions: 1,
        bytes: 9,
    };
    let index = PayloadIndex {
        transactions: vec![Commitment::from_raw([2; 32])],
        namespaces: vec![(NamespaceId(5), total)],
        total,
        refused: None,
        ranges: vec![Range { start: 0, end: 9 }],
    };
    let parts = Parts {
        payload_info: Some(PayloadInfo {
            blake3: [1; 32],
            size: 9,
            num_transactions: 1,
        }),
        payload_index: Some(index.clone()),
        certs_known: true,
        ..Default::default()
    };
    remote.save_block(&item, &parts).await.unwrap();
    let state_cert = LightClientStateUpdateCertificateV2 {
        epoch: EpochNumber::new(2),
        light_client_state: Default::default(),
        next_stake_table_state: Default::default(),
        signatures: Vec::new(),
        auth_root: Default::default(),
    };
    let state = BlockState {
        frontier: None,
        chain_config: NodeState::mock().chain_config,
        reward_changes: Vec::new(),
    };
    let later = Parts {
        state_cert: Some(state_cert.clone()),
        state: Some(state.clone()),
        ..Default::default()
    };
    remote.save_parts(item.height(), &later).await.unwrap();

    let height = item.height();
    let lookups = [
        Lookup::BlockHash(item.proposal.commit()),
        Lookup::Header(item.proposal.block_header().commit()),
        Lookup::Payload(item.proposal.payload_commitment()),
        Lookup::Before(SystemTime::now() + Duration::from_secs(1)),
    ];
    for store in [&local as &dyn Store, &remote] {
        assert_eq!(
            store.item(height).await.unwrap(),
            local.item(height).await.unwrap()
        );
        assert!(store.item(height).await.unwrap().is_some());
        assert_eq!(
            store.record(height).await.unwrap(),
            local.record(height).await.unwrap()
        );
        assert_eq!(store.record(height + 1).await.unwrap(), None);
        assert_eq!(
            store.state_cert(height).await.unwrap(),
            Some(state_cert.clone())
        );
        assert_eq!(store.state(height).await.unwrap(), Some(state.clone()));
        assert_eq!(store.state(height + 1).await.unwrap(), None);
        assert_eq!(store.cert2(height).await.unwrap(), None);
        assert_eq!(store.vid_common(height).await.unwrap(), None);
        let bounds = Bounds {
            floor: BlockNumber::genesis(),
            newest: Some(height),
        };
        assert_eq!(store.bounds().await.unwrap(), bounds);
        for lookup in &lookups {
            let found = store.height_of(lookup).await.unwrap();
            assert_eq!(found, Some(height), "{lookup:?}");
        }
        let unknown = Lookup::BlockHash(Commitment::<Leaf2>::from_raw([9; 32]));
        assert_eq!(store.height_of(&unknown).await.unwrap(), None);
        let before_genesis = Lookup::Before(SystemTime::UNIX_EPOCH);
        assert_eq!(store.height_of(&before_genesis).await.unwrap(), None);
        let place = TransactionPlace {
            hash: index.transactions[0],
            height,
            position: 0,
            location: TransactionLocation {
                namespace: NamespaceId(5),
                index_in_namespace: 0,
                range: 0..9,
            },
        };
        let found = store.find_transaction(&index.transactions[0]).await;
        assert_eq!(found.unwrap(), Some(place.clone()));
        assert_eq!(
            store.transaction_at(height, 0).await.unwrap(),
            Some(place.clone())
        );
        assert_eq!(store.transaction_at(height, 1).await.unwrap(), None);
        let places = store.transaction_places(height, Some(NamespaceId(5)), 0, 10);
        assert_eq!(places.await.unwrap(), std::slice::from_ref(&place));
        let places = store.transaction_places(height, Some(NamespaceId(6)), 0, 10);
        assert_eq!(places.await.unwrap(), []);
        let places = store.transactions_before(None, None, 10).await;
        assert_eq!(places.unwrap(), std::slice::from_ref(&place));
        let rank = TransactionRank::of(&place);
        let places = store
            .transactions_before(Some(rank), Some(NamespaceId(5)), 10)
            .await;
        assert_eq!(places.unwrap(), std::slice::from_ref(&place));
        let places = store
            .transactions_before(None, Some(NamespaceId(6)), 10)
            .await;
        assert_eq!(places.unwrap(), []);
        let places = store
            .transactions_with_hash(&index.transactions[0], 10)
            .await;
        assert_eq!(places.unwrap(), std::slice::from_ref(&place));
        let counted = HeightTotals {
            namespaces: vec![(NamespaceId(5), total)],
            refused: false,
        };
        assert_eq!(store.height_totals(height).await.unwrap(), Some(counted));
        assert_eq!(store.height_totals(height + 1).await.unwrap(), None);
        let unknown = Commitment::from_raw([8; 32]);
        assert_eq!(store.find_transaction(&unknown).await.unwrap(), None);
        let totals = store.totals(height..=height, Some(NamespaceId(5))).await;
        assert_eq!(totals.unwrap().totals, total);
        assert_eq!(
            store.totals(height..=height, None).await.unwrap().totals,
            total
        );
    }
}

/// The client reads the items and records of a range as the store does: those it has, in height
/// order, ending after `RANGE_LIMIT` of them.
#[tokio::test]
async fn ranges_read_back_through_the_client() {
    let (local, remote, _) = serve(memory_store(None)).await;
    let genesis = genesis().await;
    for height in (0..RANGE_LIMIT + 5).filter(|height| *height != 3) {
        let mut item = genesis.clone();
        *item.proposal.block_header_mut().height_mut() = height;
        let parts = Parts {
            certs_known: height % 2 == 0,
            ..Parts::default()
        };
        remote.save_block(&item, &parts).await.unwrap();
    }
    for store in [&local as &dyn Store, &remote] {
        let heights = |start: u64, end: u64| async move {
            let heights = BlockNumber::new(start)..BlockNumber::new(end);
            let items = store.items(heights.clone()).await.unwrap();
            let records = store.records(heights).await.unwrap();
            for record in &records {
                let read = store.record(record.height).await.unwrap();
                assert_eq!(Some(record), read.as_ref());
            }
            let of_records = records.iter().map(|record| *record.height);
            let of_items = items.iter().map(|item| item.proposal.height());
            assert!(of_items.clone().eq(of_records));
            of_items.collect::<Vec<_>>()
        };
        assert_eq!(heights(1, 6).await, [1, 2, 4, 5]);
        assert_eq!(
            heights(0, 1000).await,
            (0..=RANGE_LIMIT)
                .filter(|height| *height != 3)
                .collect::<Vec<_>>()
        );
        assert_eq!(heights(RANGE_LIMIT + 5, 1000).await, Vec::<u64>::new());
        assert_eq!(heights(4, 2).await, Vec::<u64>::new(), "an empty range");
        assert_eq!(heights(u64::MAX - 1, u64::MAX).await, Vec::<u64>::new());
    }
}

/// A client of several store services spreads its requests over all of them.
#[tokio::test]
async fn a_client_spreads_its_requests_over_the_store_services() {
    let (_, with_block, with_url) = serve(memory_store(None)).await;
    let (_, _, without_url) = serve(memory_store(None)).await;
    with_block
        .save_block(&genesis().await, &Parts::default())
        .await
        .unwrap();
    let remote =
        RemoteStore::connect(&[with_url.parse().unwrap(), without_url.parse().unwrap()]).unwrap();
    let mut found = HashSet::new();
    for _ in 0..1000 {
        let item = remote.item(BlockNumber::new(0)).await.unwrap();
        found.insert(item.is_some());
        if found.len() == 2 {
            return;
        }
    }
    panic!("every request went to the same store service");
}

/// A client of several store services answers from those it reaches while one is down, also one
/// that goes down while the client uses it.
#[tokio::test]
async fn a_client_answers_while_a_store_service_is_down() {
    let (_, _, up) = serve(memory_store(None)).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let later = format!("http://{}", listener.local_addr().unwrap());
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(
        Server::builder()
            .add_service(server(Arc::new(memory_store(None))))
            .serve_with_incoming_shutdown(TcpIncoming::from(listener), async {
                stopped.await.ok();
            }),
    );
    let (_kept, down) = unreachable();
    let urls = [up, down, later].map(|url| url.parse().unwrap());
    let remote = RemoteStore::connect(&urls).unwrap();
    for _ in 0..20 {
        remote.bounds().await.unwrap();
    }
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
    for _ in 0..20 {
        remote.bounds().await.unwrap();
    }
}

/// A client whose store services are all down fails its requests.
#[tokio::test]
async fn a_client_fails_while_every_store_service_is_down() {
    let (_kept, down) = unreachable();
    let remote = RemoteStore::connect(&[down.parse().unwrap()]).unwrap();
    let answer = tokio::time::timeout(Duration::from_secs(1), remote.bounds()).await;
    assert!(answer.expect("the request waited").is_err());
}

/// A request a store service takes but never answers goes to another, and fails if there is
/// none.
#[tokio::test]
async fn a_client_gives_up_on_a_store_service_that_does_not_answer() {
    // Connections complete in the listener's backlog, but nothing ever answers them.
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_url: url::Url = format!("http://{}", silent.local_addr().unwrap())
        .parse()
        .unwrap();
    let (_, _, up) = serve(memory_store(None)).await;
    let remote = RemoteStore::connect(&[silent_url.clone(), up.parse().unwrap()]).unwrap();
    let answer = tokio::time::timeout(Duration::from_secs(15), remote.bounds()).await;
    answer.expect("the request waited").unwrap();
    let remote = RemoteStore::connect(&[silent_url]).unwrap().with_retries(0);
    let answer = tokio::time::timeout(Duration::from_secs(15), remote.bounds()).await;
    assert!(answer.expect("the request waited").is_err());
}

/// The URL of a port nothing listens on, which the socket keeps for no one else to take.
fn unreachable() -> (TcpSocket, String) {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    (socket, url)
}

/// A client repeats a request as often as it is set to, also to the same store service, and
/// fails it then.
#[tokio::test]
async fn a_client_repeats_a_request_as_often_as_set() {
    let (_kept, down) = unreachable();
    let (_, _, up) = serve(memory_store(None)).await;
    let remote = RemoteStore::connect(&[down.parse().unwrap()])
        .unwrap()
        .with_retries(4);
    let err = remote.bounds().await.unwrap_err();
    assert!(err.to_string().contains("in 5 attempts"), "{err:#}");
    let remote = RemoteStore::connect(&[down.parse().unwrap(), up.parse().unwrap()])
        .unwrap()
        .with_retries(0);
    let mut failed = 0;
    for _ in 0..50 {
        failed += usize::from(remote.bounds().await.is_err());
    }
    assert!(
        failed > 0,
        "a request went to another store service without retries"
    );
}

/// A client needs a store service to connect to.
#[test]
fn a_client_needs_a_store_service() {
    assert!(RemoteStore::connect(&[]).is_err());
}

/// The client finds missing heights and parts as the store does.
#[tokio::test]
async fn missing_heights_are_found_as_the_store_finds_them() {
    let (local, remote, _) = serve(memory_store(None)).await;
    for height in [0, 2, 4] {
        let mut item = genesis().await;
        *item.proposal.block_header_mut().height_mut() = height;
        remote.save_block(&item, &Parts::default()).await.unwrap();
    }
    let ranges = |ranges: &[(u64, u64)]| {
        ranges
            .iter()
            .map(|&(start, end)| BlockNumber::new(start)..BlockNumber::new(end))
            .collect::<Vec<_>>()
    };
    let vid_common = Missing::Part(Part::VidCommon);
    let cases = [
        (
            Missing::Item,
            3,
            Order::OldestFirst,
            ranges(&[(1, 2), (3, 4)]),
        ),
        (Missing::Item, 1, Order::NewestFirst, ranges(&[(3, 4)])),
        (
            vid_common,
            3,
            Order::OldestFirst,
            ranges(&[(0, 1), (2, 3), (4, 5)]),
        ),
        (vid_common, 2, Order::NewestFirst, ranges(&[(4, 5), (2, 3)])),
    ];
    let within = BlockNumber::genesis()..BlockNumber::new(6);
    for (what, limit, order, expected) in cases {
        for store in [&local as &dyn Store, &remote] {
            let found = store.missing(what, within.clone(), limit, order).await;
            assert_eq!(found.unwrap(), expected, "{what:?} {order:?}");
        }
    }
}

/// The change stream sends at once, and again after a write.
#[tokio::test]
async fn changes_come_at_once_and_after_writes() {
    let (_, remote, _) = serve(memory_store(None)).await;
    let mut changes = remote.changes().await.unwrap();
    let wait = Duration::from_secs(10);
    timeout(wait, changes.next()).await.unwrap().unwrap();
    remote
        .save_block(&genesis().await, &Parts::default())
        .await
        .unwrap();
    timeout(wait, changes.next()).await.unwrap().unwrap();
}

/// Many writes while nobody reads the change stream come as one element, and leave the stream and
/// the connection working: HTTP/2 closes a connection with many small unread frames.
#[tokio::test]
async fn unread_changes_come_as_one() {
    let (_, remote, _) = serve(memory_store(None)).await;
    let mut changes = remote.changes().await.unwrap();
    let wait = Duration::from_secs(10);
    timeout(wait, changes.next()).await.unwrap().unwrap();
    for height in 0..500 {
        let mut item = genesis().await;
        *item.proposal.block_header_mut().height_mut() = height;
        remote.save_block(&item, &Parts::default()).await.unwrap();
    }
    sleep(Duration::from_millis(200)).await;

    timeout(wait, changes.next()).await.unwrap().unwrap();
    let more = timeout(Duration::from_millis(200), changes.next()).await;
    assert!(
        more.is_err(),
        "the unread changes came as more than one element"
    );
    let newest = remote.bounds().await.unwrap().newest;
    assert_eq!(newest, Some(BlockNumber::new(499)));
    let mut item = genesis().await;
    *item.proposal.block_header_mut().height_mut() = 500;
    remote.save_block(&item, &Parts::default()).await.unwrap();
    timeout(wait, changes.next()).await.unwrap().unwrap();
}

/// Pruning forgets the state after the heights it forgets, but keeps what the reward balances of
/// the heights after are rebuilt from.
#[tokio::test]
async fn pruning_forgets_the_state_of_pruned_heights() {
    let store = memory_store(None);
    let row = StateRow {
        frontier: None,
        chain_config: ChainConfig::default(),
    };
    let rewards = vec![(RewardAccountV2::default(), RewardAmount::from(3u64))];
    for height in 0..5 {
        let mut item = genesis().await;
        *item.proposal.block_header_mut().height_mut() = height;
        store.save_block(&item, &Parts::default()).await.unwrap();
        let write = (height == 0).then(|| RewardWrite::All(rewards.clone()));
        store
            .save_state_row(BlockNumber::new(height), &row, write.as_ref())
            .await
            .unwrap();
    }
    store.prune(Duration::from_secs(60), 2).await.unwrap();
    assert_eq!(store.bounds().await.unwrap().floor, BlockNumber::new(3));
    assert_eq!(store.state_row(BlockNumber::new(2)).await.unwrap(), None);
    assert_eq!(
        store.state_row(BlockNumber::new(3)).await.unwrap(),
        Some(row)
    );
    let kept = store.reward_balances(BlockNumber::new(4)).await.unwrap();
    assert_eq!(kept.map(|kept| kept.balances), Some(rewards));
}

/// Membership saved through the client reads back the same through both.
#[tokio::test]
async fn membership_reads_back_as_written() {
    let (local, remote, _) = serve(memory_store(None)).await;
    let epoch = EpochNumber::new(3);
    let mut update = EpochMembership::default();
    update.stake = Some((Default::default(), None, None, SchemeId::Bls));
    update.drb_result = Some([4; 32]);
    update.root = Some(genesis().await.proposal.block_header().clone());
    remote.save_membership(epoch, update.clone()).await.unwrap();
    let exit = |byte: u8| {
        StakeTableEvent::Deregister(StakeTableV3::ValidatorExit {
            validator: Address::with_last_byte(byte),
        })
    };
    let events = vec![((3, 0), exit(1)), ((3, 1), exit(2))];
    remote.save_events(8, events).await.unwrap();
    let input = DrbInput {
        epoch: 3,
        iteration: 2,
        value: [5; 32],
        difficulty_level: 10,
    };
    remote.save_drb_input(input.clone()).await.unwrap();

    for store in [&local as &dyn Store, &remote] {
        assert_eq!(store.membership(epoch).await.unwrap(), update);
        let memberships = store.memberships(None, 10).await.unwrap();
        assert_eq!(memberships, vec![(epoch, update.clone())]);
        assert!(store.memberships(Some(epoch), 10).await.unwrap().is_empty());
        let stakes = store.stakes(None, 10).await.unwrap();
        assert_eq!(stakes, vec![(epoch, update.stake.clone().unwrap())]);
        let events = store.events((3, 1), 10, 10).await.unwrap();
        assert_eq!(events.until, Some(8));
        assert_eq!(events.events, vec![((3, 1), exit(2))]);
        assert_eq!(store.drb_input(3).await.unwrap(), Some(input.clone()));
        assert_eq!(store.drb_input(4).await.unwrap(), None);
        let older = DrbInput {
            iteration: 1,
            ..input.clone()
        };
        assert!(store.save_drb_input(older).await.is_err());
    }
}

/// A payload saved through the client reads back the same through both, in chunks, and the
/// height whose block has it learns of it.
#[tokio::test]
async fn a_payload_reads_back_as_saved() {
    let (local, remote, _) = serve(memory_store(None)).await;
    let item = genesis().await;
    let commitment = item.proposal.payload_commitment();
    let ns_table = item.proposal.block_header().metadata().clone();
    let payload = Bytes::from(vec![3; 2 * CHUNK_SIZE + 1]);
    for store in [&local as &dyn Store, &remote] {
        let status = store.payload_status(&commitment).await.unwrap();
        assert_eq!(status, PayloadStatus::default());
        assert!(store.payload(&commitment, None).await.unwrap().is_none());
    }
    remote.save_block(&item, &Parts::default()).await.unwrap();
    remote
        .save_payload(&commitment, &ns_table, payload.clone())
        .await
        .unwrap();

    let stored = PayloadStatus {
        held: true,
        stored: true,
    };
    for store in [&local as &dyn Store, &remote] {
        assert_eq!(store.payload_status(&commitment).await.unwrap(), stored);
        assert_eq!(read(store, &commitment, None).await, payload);
        assert_eq!(
            read(store, &commitment, Some(5..7)).await,
            payload.slice(5..7)
        );
        assert_eq!(read(store, &commitment, Some(9..9)).await, Bytes::new());
        let parts = store.record(item.height()).await.unwrap().unwrap().parts();
        assert_eq!(
            parts.unwrap().payload_info.unwrap().size,
            payload.len() as u64
        );
        for part in [Part::PayloadInfo, Part::Index, Part::PayloadStored] {
            let within = item.height()..item.height() + 1;
            let missing = store.missing(Missing::Part(part), within, 10, Order::OldestFirst);
            assert_eq!(missing.await.unwrap(), vec![], "{part:?}");
        }
    }
}

/// The stores share one SQLite database, and a block, its payload and what consensus sent about
/// epochs read back through the client as saved, also after the database is opened again. The
/// tables of every store are listed with their rows.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_store_in_one_sqlite_database_reads_back_as_saved() {
    let dir = tempfile::tempdir().unwrap();
    let objects = Arc::new(InMemory::new());
    let open = async || {
        let pool = crate::sqlite::tmp_pool(&dir.path().join("store.db")).await;
        let chain = ChainStore::sqlite(pool.clone()).await.unwrap();
        let objects = Objects::new(objects.clone(), "payloads", None).unwrap();
        let payloads = PayloadStore::sqlite(pool.clone(), chain, objects)
            .await
            .unwrap();
        let epochs = EpochStore::sqlite(pool.clone()).await.unwrap();
        let membership = MembershipStore::sqlite(pool.clone()).await.unwrap();
        let states = StateStore::sqlite(pool).await.unwrap();
        LocalStore::new(payloads, epochs, membership, states)
    };
    let item = genesis().await;
    let commitment = item.proposal.payload_commitment();
    let ns_table = item.proposal.block_header().metadata().clone();
    let payload = Bytes::from(vec![3; CHUNK_SIZE + 1]);
    let epoch = EpochNumber::new(7);
    let records = vec![crate::epochs::tests::signed_record(7, 0, 1, "api")];
    {
        let (local, remote, _) = serve(open().await).await;
        remote.save_block(&item, &Parts::default()).await.unwrap();
        remote
            .save_payload(&commitment, &ns_table, payload.clone())
            .await
            .unwrap();
        local
            .save_service_records(epoch, records.clone())
            .await
            .unwrap();
    }

    let (_, remote, _) = serve(open().await).await;
    assert_eq!(
        remote.item(item.height()).await.unwrap(),
        Some(item.clone())
    );
    assert_eq!(read(&remote, &commitment, None).await, payload);
    let status = remote.payload_status(&commitment).await.unwrap();
    assert!(status.held && status.stored);
    let within = item.height()..item.height() + 1;
    let missing = remote.missing(Missing::Part(Part::Index), within, 10, Order::OldestFirst);
    assert_eq!(missing.await.unwrap(), vec![]);
    let latest = Some((epoch, records));
    assert_eq!(remote.service_records(None).await.unwrap(), latest);
    let tables = remote.table_sizes().await.unwrap();
    let items = tables.iter().find(|table| table.name == "chain_items");
    let items = items.expect("the chain's items are listed");
    assert_eq!((items.rows, items.bytes), (1, None));
    let names: Vec<_> = tables.iter().map(|table| table.name.as_str()).collect();
    assert!(
        names.iter().any(|name| name.starts_with("state_")),
        "{names:?}"
    );
}

/// A read of more than a chunk gets the payload's URL if readers can reach the object store; a
/// smaller one gets the bytes.
#[tokio::test]
async fn a_large_read_gets_the_url() {
    let (_, remote, _) = serve(memory_store(Some("http://objects.test/bucket"))).await;
    let item = genesis().await;
    let commitment = item.proposal.payload_commitment();
    let ns_table = item.proposal.block_header().metadata().clone();
    let payload = Bytes::from(vec![3; CHUNK_SIZE + 1]);
    remote
        .save_payload(&commitment, &ns_table, payload.clone())
        .await
        .unwrap();
    let Some(PayloadSource::Url(url)) = remote.payload(&commitment, None).await.unwrap() else {
        panic!("a large read gets the URL");
    };
    let url = url.as_str();
    assert!(
        url.starts_with("http://objects.test/bucket/payloads/"),
        "{url}"
    );
    assert!(!url.contains('~'), "{url}");
    assert_eq!(
        read(&remote, &commitment, Some(0..9)).await,
        payload.slice(0..9)
    );
}

/// What consensus sent about epochs reads back through both.
#[tokio::test]
async fn stake_tables_and_records_read_back_as_saved() {
    let (local, remote, _) = serve(memory_store(None)).await;
    let table: Vec<PeerConfig<espresso_types::SeqTypes>> = Vec::new();
    let epoch = EpochNumber::new(7);
    local.save_stake_table(epoch, &table).await.unwrap();
    let records = vec![crate::epochs::tests::signed_record(7, 0, 1, "api")];
    local
        .save_service_records(epoch, records.clone())
        .await
        .unwrap();
    for store in [&local as &dyn Store, &remote] {
        assert_eq!(store.stake_table(epoch).await.unwrap(), Some(table.clone()));
        assert_eq!(store.stake_table(epoch + 1).await.unwrap(), None);
        let latest = Some((epoch, records.clone()));
        assert_eq!(store.service_records(None).await.unwrap(), latest);
        assert_eq!(store.service_records(Some(epoch)).await.unwrap(), latest);
        assert_eq!(store.service_records(Some(epoch + 1)).await.unwrap(), None);
    }
}

/// A checkpoint saved through a store service replaces the events up to its block, one saved
/// over another than the expected comes back as moved, and old epochs are forgotten.
#[tokio::test]
async fn checkpoints_and_old_epochs_through_the_service() {
    let (_, remote, _) = serve(memory_store(None)).await;
    let exit = |block: u64| {
        let validator = Address::with_last_byte(block as u8);
        let exit = StakeTableEvent::Deregister(StakeTableV3::ValidatorExit { validator });
        ((block, 0), exit)
    };
    let events: Vec<_> = (1..=4).map(exit).collect();
    remote.save_events(4, events.clone()).await.unwrap();
    let table: Vec<PeerConfig<espresso_types::SeqTypes>> = Vec::new();
    let mut membership = EpochMembership::default();
    membership.stake = Some((Default::default(), None, None, SchemeId::Bls));
    for epoch in [5, 8] {
        let epoch = EpochNumber::new(epoch);
        remote.save_stake_table(epoch, &table).await.unwrap();
        remote
            .save_membership(epoch, membership.clone())
            .await
            .unwrap();
    }

    let checkpoint = Checkpoint::new(EpochNumber::new(8), 2, Default::default());
    remote.save_checkpoint(None, &checkpoint).await.unwrap();
    assert_eq!(remote.checkpoint().await.unwrap(), Some(checkpoint.clone()));
    let read = remote.events((0, 0), u64::MAX, 10).await.unwrap();
    assert_eq!(read.events, events[2..].to_vec());
    let err = remote.save_checkpoint(None, &checkpoint).await.unwrap_err();
    assert!(err.is::<CheckpointMoved>(), "{err:#}");

    remote
        .forget_epochs_before(EpochNumber::new(6))
        .await
        .unwrap();
    let (old, kept) = (EpochNumber::new(5), EpochNumber::new(8));
    assert_eq!(remote.stake_table(old).await.unwrap(), None);
    assert_eq!(remote.stake_table(kept).await.unwrap(), Some(table));
    assert_eq!(
        remote.membership(old).await.unwrap(),
        EpochMembership::default()
    );
    assert_eq!(remote.membership(kept).await.unwrap(), membership);
}

/// A lease taken through a store service is held by its holder alone until its time runs out.
#[tokio::test]
async fn a_lease_is_held_through_the_service() {
    let (_, remote, _) = serve(memory_store(None)).await;
    let ttl = Duration::from_millis(200);
    assert!(remote.lease("work", "a", ttl).await.unwrap());
    assert!(!remote.lease("work", "b", ttl).await.unwrap());
    assert!(remote.lease("work", "a", ttl).await.unwrap());
    sleep(ttl * 2).await;
    assert!(remote.lease("work", "b", ttl).await.unwrap());
}

/// The state after a height, its reward balances, chain config and the fee balances are kept
/// and read through a store service.
#[tokio::test]
async fn the_state_is_kept_through_the_service() {
    let (_, remote, _) = serve(memory_store(None)).await;
    assert_eq!(remote.newest_state_row().await.unwrap(), None);
    let height = BlockNumber::new(5);
    let row = StateRow {
        frontier: None,
        chain_config: ChainConfig::default(),
    };
    let all = vec![(RewardAccountV2::default(), RewardAmount::from(3u64))];
    let changes = vec![(RewardAccountV2::default(), RewardAmount::from(4u64))];
    remote
        .save_state_row(height, &row, Some(&RewardWrite::All(all.clone())))
        .await
        .unwrap();
    let next = BlockNumber::new(6);
    remote
        .save_state_row(next, &row, Some(&RewardWrite::Changes(changes.clone())))
        .await
        .unwrap();
    assert_eq!(remote.state_row(height).await.unwrap(), Some(row.clone()));
    assert_eq!(remote.newest_state_row().await.unwrap(), Some((next, row)));
    let stored = |balances, changes| Some(StoredRewards { balances, changes });
    assert_eq!(
        remote.reward_balances(height).await.unwrap(),
        stored(all, 0)
    );
    assert_eq!(
        remote.reward_balances(next).await.unwrap(),
        stored(changes, 1)
    );
    let config = ChainConfig::default();
    assert_eq!(
        remote.chain_config(config.commit()).await.unwrap(),
        Some(config)
    );

    let other = ChainConfig {
        base_fee: 9u64.into(),
        ..Default::default()
    };
    remote.save_chain_config(&other).await.unwrap();
    assert_eq!(
        remote.chain_config(other.commit()).await.unwrap(),
        Some(other)
    );
    let fees = vec![(FeeAccount::default(), FeeAmount::from(4u64))];
    remote.save_fee_balances(&fees).await.unwrap();
    assert_eq!(remote.fee_balances().await.unwrap(), Some(fees));
}

/// What the store does not serve yet is answered as unimplemented.
#[tokio::test]
async fn what_is_not_served_is_unimplemented() {
    let (_, _, url) = serve(memory_store(None)).await;
    let mut client = proto::store_client::StoreClient::connect(url)
        .await
        .unwrap();
    let request = proto::ClearStakeTablesRequest::default();
    let status = client.clear_stake_tables(request).await.unwrap_err();
    assert_eq!(status.code(), Code::Unimplemented);
}

/// A malformed request is refused as invalid.
#[tokio::test]
async fn a_malformed_request_is_invalid() {
    let (_, _, url) = serve(memory_store(None)).await;
    let mut client = proto::store_client::StoreClient::connect(url)
        .await
        .unwrap();
    let request = proto::GetMissingRequest {
        part: Some(proto::Part::Unspecified.into()),
        ..Default::default()
    };
    let status = client.get_missing(request).await.unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);

    let chunk = proto::SavePayloadRequest {
        event: Some(proto::save_payload_request::Event::Chunk(Bytes::new())),
    };
    let status = client
        .save_payload(stream::iter([chunk]))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
}

/// A store in memory, whose payloads readers reach at `public_url`, if given.
pub(crate) fn memory_store(public_url: Option<&str>) -> LocalStore {
    let public_url = public_url.map(|url| url.parse().unwrap());
    let objects = Objects::new(Arc::new(InMemory::new()), "payloads", public_url).unwrap();
    let payloads = PayloadStore::memory(ChainStore::memory(), objects);
    let membership = MembershipStore::kv(Arc::new(MemStore::new()));
    LocalStore::new(
        payloads,
        EpochStore::memory(),
        membership,
        StateStore::memory(),
    )
}

/// A store service over `local`, a client of it, and its URL.
async fn serve(local: LocalStore) -> (LocalStore, RemoteStore, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(
        Server::builder()
            .add_service(server(Arc::new(local.clone())))
            .serve_with_incoming(TcpIncoming::from(listener)),
    );
    let remote = RemoteStore::connect(&[url.parse().unwrap()]).unwrap();
    (local, remote, url)
}

pub(crate) async fn genesis() -> Item {
    let instance = NodeState::mock().with_current_version(NEW_PROTOCOL_VERSION);
    let state = ValidatedState {
        chain_config: instance.chain_config.into(),
        ..Default::default()
    };
    let upgrade = Upgrade::trivial(NEW_PROTOCOL_VERSION);
    Item {
        proposal: Leaf2::genesis(&state, &instance, NEW_PROTOCOL_VERSION).await,
        cert1: QuorumCertificate2::genesis(&state, &instance, upgrade).await,
    }
}

/// The bytes `store` serves of the payload `commitment` in `range`.
async fn read(store: &dyn Store, commitment: &VidCommitment, range: Option<Range<u64>>) -> Bytes {
    let source = store.payload(commitment, range).await.unwrap();
    let Some(PayloadSource::Chunks(chunks)) = source else {
        panic!("no bytes of {commitment}: {source:?}");
    };
    let chunks: Vec<Bytes> = chunks.try_collect().await.unwrap();
    assert!(chunks.iter().all(|chunk| chunk.len() <= MAX_MESSAGE_SIZE));
    chunks.concat().into()
}
