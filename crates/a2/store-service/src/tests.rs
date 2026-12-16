//! A client of the store service reads and writes as the store it serves.

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use alloy::primitives::Address;
use committable::{Commitment, Committable};
use consensus_store::mem::MemStore;
use espresso_types::{Leaf2, NamespaceId, NodeState, ValidatedState, v0_3::StakeTableEvent};
use futures::StreamExt;
use hotshot_contract_adapter::sol_types::StakeTableV3;
use hotshot_types::{
    data::{BlockNumber, EpochNumber},
    drb::DrbInput,
    simple_certificate::{LightClientStateUpdateCertificateV2, QuorumCertificate2},
    traits::signature_key::SchemeId,
};
use membership::{EpochMembership, MembershipStore};
use store_api::{
    Bounds, Item, Lookup, Missing, Order, Part, Parts, PayloadIndex, PayloadInfo, RemoteStore,
    Store, Totals, proto,
};
use tokio::{net::TcpListener, time::timeout};
use tonic::{
    Code,
    transport::{Server, server::TcpIncoming},
};
use versions::{NEW_PROTOCOL_VERSION, Upgrade};

use crate::{LocalStore, chain::ChainStore, server};

/// A block saved through the client reads back the same through both.
#[tokio::test]
async fn a_block_reads_back_as_written() {
    let (local, remote, _) = serve().await;
    let item = genesis().await;
    let total = Totals {
        transactions: 1,
        bytes: 9,
    };
    let index = PayloadIndex {
        transactions: vec![Commitment::from_raw([2; 32])],
        namespaces: vec![(NamespaceId(5), total)],
        total,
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
    let later = Parts {
        state_cert: Some(state_cert.clone()),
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
        let found = store.find_transaction(&index.transactions[0]).await;
        assert_eq!(found.unwrap(), Some((height, 0)));
        let unknown = Commitment::from_raw([8; 32]);
        assert_eq!(store.find_transaction(&unknown).await.unwrap(), None);
        let totals = store.totals(height..=height, Some(NamespaceId(5))).await;
        assert_eq!(totals.unwrap(), total);
        assert_eq!(store.totals(height..=height, None).await.unwrap(), total);
    }
}

/// The client finds missing heights and parts as the store does.
#[tokio::test]
async fn missing_heights_are_found_as_the_store_finds_them() {
    let (local, remote, _) = serve().await;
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
    let (_, remote, _) = serve().await;
    let mut changes = remote.changes().await.unwrap();
    let wait = Duration::from_secs(10);
    timeout(wait, changes.next()).await.unwrap().unwrap();
    remote
        .save_block(&genesis().await, &Parts::default())
        .await
        .unwrap();
    timeout(wait, changes.next()).await.unwrap().unwrap();
}

/// Membership saved through the client reads back the same through both.
#[tokio::test]
async fn membership_reads_back_as_written() {
    let (local, remote, _) = serve().await;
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

/// What the store does not serve yet is answered as unimplemented.
#[tokio::test]
async fn what_is_not_served_is_unimplemented() {
    let (_, _, url) = serve().await;
    let mut client = proto::store_client::StoreClient::connect(url)
        .await
        .unwrap();
    let request = proto::LeaseRequest::default();
    let status = client.lease(request).await.unwrap_err();
    assert_eq!(status.code(), Code::Unimplemented);
}

/// A malformed request is refused as invalid.
#[tokio::test]
async fn a_malformed_request_is_invalid() {
    let (_, _, url) = serve().await;
    let mut client = proto::store_client::StoreClient::connect(url)
        .await
        .unwrap();
    let request = proto::GetMissingRequest {
        part: Some(proto::Part::Unspecified.into()),
        ..Default::default()
    };
    let status = client.get_missing(request).await.unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
}

/// A store in memory, a store service over it, a client of it, and its URL.
async fn serve() -> (LocalStore, RemoteStore, String) {
    let membership = MembershipStore::kv(Arc::new(MemStore::new()));
    let local = LocalStore::new(ChainStore::memory(), membership);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(
        Server::builder()
            .add_service(server(Arc::new(local.clone())))
            .serve_with_incoming(TcpIncoming::from(listener)),
    );
    let remote = RemoteStore::connect(&url).unwrap();
    (local, remote, url)
}

async fn genesis() -> Item {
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
