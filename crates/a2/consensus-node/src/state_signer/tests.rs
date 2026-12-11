use std::{num::NonZeroU64, sync::Arc, time::Duration};

use alloy::primitives::U256;
use async_lock::Mutex;
use axum::{Router, body::Bytes, extract::State, routing::post};
use consensus_store::mem::MemStore;
use espresso_catchup::NullStateCatchup;
use espresso_types::{
    EpochCommittees, L1ClientOptions, Leaf2, NodeState, PubKey, ValidatedState,
    v0_3::{ChainConfig, Fetcher},
};
use hotshot_types::{PeerConfig, traits::signature_key::SignatureKey};
use membership::MembershipStore;
use tokio::{net::TcpListener, sync::mpsc};
use vbs::{BinarySerializer, Serializer};
use versions::NEW_PROTOCOL_VERSION;

use super::*;

const EPOCH_HEIGHT: u64 = 10;
const SIGNERS: u64 = 4;

fn state_key(i: u64) -> StateKeyPair {
    StateKeyPair::generate_from_seed_indexed([0; 32], i)
}

/// A membership on a fixed committee for the first two epochs, which reads nothing from L1.
fn membership() -> EpochMembershipCoordinator<SeqTypes> {
    membership_in(MembershipStore::kv(Arc::new(MemStore::new())))
}

/// A membership on a fixed committee for the first two epochs, kept in `store`, which reads
/// nothing from L1.
pub(crate) fn membership_in(store: MembershipStore) -> EpochMembershipCoordinator<SeqTypes> {
    let committee: Vec<_> = (0..SIGNERS)
        .map(|i| PeerConfig {
            stake_table_entry: PubKey::generated_from_seed_indexed([0; 32], i)
                .0
                .stake_table_entry(U256::from(100)),
            state_ver_key: state_key(i).ver_key(),
            connect_info: None,
        })
        .collect();
    let l1 = L1ClientOptions::default()
        .connect(vec!["http://127.0.0.1:1".parse().unwrap()])
        .unwrap();
    let fetcher = Fetcher::new(
        Arc::new(NullStateCatchup::default()),
        Arc::new(Mutex::new(store.clone())),
        l1,
        ChainConfig::default(),
    );
    let committees = EpochCommittees::new(
        committee.clone(),
        committee,
        None,
        fetcher,
        EPOCH_HEIGHT,
        EpochNumber::new(1),
    )
    .unwrap();
    let length = NonZeroU64::new(EPOCH_HEIGHT).unwrap();
    EpochMembershipCoordinator::new(committees, length, &store)
}

async fn decided(height: u64) -> DecidedLeaf {
    let instance = NodeState::mock().with_current_version(NEW_PROTOCOL_VERSION);
    let state = ValidatedState {
        chain_config: instance.chain_config.into(),
        ..Default::default()
    };
    let mut leaf = Leaf2::genesis(&state, &instance, NEW_PROTOCOL_VERSION).await;
    *leaf.block_header_mut().height_mut() = height;
    DecidedLeaf {
        header: leaf.block_header().clone(),
        view: ViewNumber::new(height + 1),
    }
}

fn signer(key: u64, membership: &EpochMembershipCoordinator<SeqTypes>, relay: Url) -> StateSigner {
    StateSigner::new(
        state_key(key).sign_key(),
        relay,
        membership.clone(),
        EPOCH_HEIGHT,
        SIGNERS as usize,
    )
}

/// A member signs the state of a block before the epoch root, with both signatures over the
/// state and the commitment of its epoch's stake table.
#[tokio::test]
async fn signs_the_state_of_a_decided_block() {
    let membership = membership();
    let relay: Url = "http://127.0.0.1:1".parse().unwrap();
    let leaf = decided(3).await;
    let body = signer(0, &membership, relay.clone())
        .request(&leaf)
        .unwrap()
        .expect("a member signs");
    assert_eq!(
        body.state,
        leaf.header.get_light_client_state(leaf.view).unwrap()
    );
    let digest = derive_signed_state_digest(&body.state, &body.next_stake, &body.auth_root);
    assert!(<SchnorrPubKey as LCV3StateSignatureKey>::verify_state_sig(
        &body.key,
        &body.signature,
        digest
    ));
    assert!(<SchnorrPubKey as LCV2StateSignatureKey>::verify_state_sig(
        &body.key,
        &body.v2_signature,
        &body.state,
        &body.next_stake
    ));

    // Consensus signs the last blocks of an epoch, from its root on.
    let root = hotshot_types::utils::root_block_in_epoch(1, EPOCH_HEIGHT);
    let mut signer0 = signer(0, &membership, relay.clone());
    assert!(signer0.request(&decided(root).await).unwrap().is_none());
    // A key outside the stake table signs nothing.
    assert!(
        signer(9, &membership, relay)
            .request(&leaf)
            .unwrap()
            .is_none()
    );
}

/// The signature reaches the relay server as the relay server decodes it.
#[tokio::test]
async fn sends_the_signature_to_the_relay_server() {
    let membership = membership();
    let (received_tx, mut received) = mpsc::unbounded_channel::<Bytes>();
    let app = Router::new()
        .route(
            "/api/state",
            post(
                |State(tx): State<mpsc::UnboundedSender<Bytes>>, body: Bytes| async move {
                    let _ = tx.send(body);
                },
            ),
        )
        .with_state(received_tx);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay: Url = format!("http://{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });

    let (tx, rx) = broadcast::channel(4);
    tokio::spawn(signer(1, &membership, relay).run(rx));
    let leaf = decided(4).await;
    tx.send(leaf.clone()).unwrap();
    let body = tokio::time::timeout(Duration::from_secs(10), received.recv())
        .await
        .expect("the relay server receives a signature")
        .unwrap();
    let body: LCV3StateSignatureRequestBody =
        Serializer::<RelayApiVersion>::deserialize(&body).unwrap();
    assert_eq!(body.key, state_key(1).ver_key());
    assert_eq!(body.state.block_height, 4);
}
