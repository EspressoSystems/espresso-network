use std::{sync::Arc, time::Duration};

use alloy::primitives::{Address, U256, address};
use committable::Committable;
use espresso_types::{
    ChainConfig, Header, MAINNET_CHAIN_ID, StakeTableState, ValidatorSet, dynamic_block_reward,
    known_initial_supply, peer_config,
    testing::TestValidator,
    v0_1::L1BlockInfo,
    v0_3::{ResolvableChainConfig, StakeTableEvent, consensus_scheme},
};
use hotshot_contract_adapter::sol_types::StakeTableV3::Delegated;
use hotshot_types::{
    PeerConfig, data::EpochNumber, traits::signature_key::SchemeId, utils::root_block_in_epoch,
};
use rand::{SeedableRng, rngs::StdRng};
use store_api::{EpochMembership, Item, Parts, Store};
use store_service::LocalStore;
use versions::NEW_PROTOCOL_VERSION;

use super::StakeTableBuilder;
use crate::tests::{item_at, memory_store};

const EPOCH_HEIGHT: u64 = 10;

const FIRST_EPOCH: u64 = 1;

/// How many L1 blocks pass per epoch: the root of epoch `k` has L1 block `k * L1_PER_EPOCH`
/// finalized.
const L1_PER_EPOCH: u64 = 100;

/// The L1 block up to which the store holds every event, after all of them.
const EVENTS_UNTIL: u64 = 1000;

const MAINNET_STAKE_TABLE_CONTRACT: Address =
    address!("0xcef474d372b5b09defe2af187bf17338dc704451");

/// A store missing the stake tables of every epoch gets those of the epochs after the first two
/// whose next root it holds, each as replaying the events to its root defines, with the hash the
/// root before decided and no block reward on a network of unknown supply.
#[tokio::test]
async fn builds_the_stake_tables_consensus_did_not_send() {
    let chain = Chain::new(None);
    let store = memory_store();
    chain.save(&store, 0..=60).await;
    chain.save_events(&store, EVENTS_UNTIL).await;
    builder(&store, "me").pass().await.unwrap();

    for epoch in [1, 2, 8] {
        assert_eq!(table(&store, epoch).await, None, "epoch {epoch}");
    }
    for epoch in 3..=7 {
        chain.assert_built(&store, epoch).await;
        let (_, reward, ..) = membership_stake(&store, epoch).await;
        assert_eq!(reward, None, "epoch {epoch}");
    }
}

/// A stake table consensus sent is kept as it is.
#[tokio::test]
async fn keeps_the_stake_tables_consensus_sent() {
    let chain = Chain::new(None);
    let store = memory_store();
    chain.save(&store, 0..=60).await;
    chain.save_events(&store, EVENTS_UNTIL).await;
    let sent: Vec<PeerConfig<espresso_types::SeqTypes>> = Vec::new();
    let mut membership = EpochMembership::default();
    membership.stake = Some((Default::default(), None, None, SchemeId::Bls));
    let epoch = EpochNumber::new(4);
    store.save_stake_table(epoch, &sent).await.unwrap();
    store
        .save_membership(epoch, membership.clone())
        .await
        .unwrap();
    // Consensus sent epoch 5's stake table, its membership is still on the way.
    let epoch5 = EpochNumber::new(5);
    store.save_stake_table(epoch5, &sent).await.unwrap();
    builder(&store, "me").pass().await.unwrap();

    assert_eq!(table(&store, 4).await, Some(sent.clone()));
    assert_eq!(store.membership(epoch).await.unwrap(), membership);
    assert_eq!(table(&store, 5).await, Some(sent));
    for epoch in [3, 6, 7] {
        chain.assert_built(&store, epoch).await;
    }
}

/// A replayed stake table whose hash is not the one the root before decided is not stored, and
/// the builder stops before it.
#[tokio::test]
async fn refuses_a_stake_table_the_root_before_did_not_decide() {
    let mut chain = Chain::new(None);
    chain.wrong_hash = Some(5);
    let store = memory_store();
    chain.save(&store, 0..=60).await;
    chain.save_events(&store, EVENTS_UNTIL).await;
    let err = builder(&store, "me").pass().await.unwrap_err();
    assert!(format!("{err:#}").contains("epoch 5"), "{err:#}");

    for epoch in [3, 4] {
        chain.assert_built(&store, epoch).await;
    }
    for epoch in 5..=7 {
        assert_eq!(table(&store, epoch).await, None, "epoch {epoch}");
    }
}

/// Roots of a version without the next stake table's hash leave the replayed stake tables
/// unchecked, as consensus does.
#[tokio::test]
async fn stores_unchecked_stake_tables_of_roots_without_a_hash() {
    let mut chain = Chain::new(None);
    chain.without_hashes = true;
    let store = memory_store();
    chain.save(&store, 0..=60).await;
    chain.save_events(&store, EVENTS_UNTIL).await;
    builder(&store, "me").pass().await.unwrap();
    for epoch in 3..=7 {
        chain.assert_built(&store, epoch).await;
    }
}

/// The builder stops at the first epoch whose events the store does not hold yet, and goes on
/// once it does.
#[tokio::test]
async fn waits_for_the_events_an_epoch_needs() {
    let chain = Chain::new(None);
    let store = memory_store();
    chain.save(&store, 0..=60).await;
    chain.save_events(&store, 2 * L1_PER_EPOCH + 50).await;
    let mut builder = builder(&store, "me");
    builder.pass().await.unwrap();
    for epoch in [3, 4] {
        chain.assert_built(&store, epoch).await;
    }
    assert_eq!(table(&store, 5).await, None);

    chain.save_events(&store, EVENTS_UNTIL).await;
    builder.pass().await.unwrap();
    for epoch in 3..=7 {
        chain.assert_built(&store, epoch).await;
    }
}

/// The builder waits for the roots it needs too.
#[tokio::test]
async fn waits_for_the_roots_an_epoch_needs() {
    let chain = Chain::new(None);
    let store = memory_store();
    chain.save(&store, 0..=30).await;
    chain.save(&store, 40..=60).await;
    chain.save_events(&store, EVENTS_UNTIL).await;
    let mut builder = builder(&store, "me");
    builder.pass().await.unwrap();
    // The root of epoch 3, at height 25, is there; that of epoch 4, at 35, is not.
    chain.assert_built(&store, 3).await;
    chain.assert_built(&store, 4).await;
    assert_eq!(table(&store, 5).await, None);

    chain.save(&store, 31..=39).await;
    builder.pass().await.unwrap();
    for epoch in 3..=7 {
        chain.assert_built(&store, epoch).await;
    }
}

/// Another API service holding the lease builds, so this one does not.
#[tokio::test]
async fn builds_only_under_the_lease() {
    let chain = Chain::new(None);
    let store = memory_store();
    chain.save(&store, 0..=60).await;
    chain.save_events(&store, EVENTS_UNTIL).await;
    let ttl = Duration::from_secs(60);
    assert!(store.lease(super::LEASE, "other", ttl).await.unwrap());
    builder(&store, "me").pass().await.unwrap();
    assert_eq!(table(&store, 3).await, None);
}

/// A store that prunes heights keeps a checkpoint at the first epoch whose roots it holds in
/// place of the events before, moves it along with its pruned heights, and forgets the epochs
/// whose heights it pruned.
#[tokio::test]
async fn moves_the_checkpoint_with_the_pruned_heights() {
    let chain = Chain::new(None);
    let store = memory_store();
    chain.save(&store, 0..=60).await;
    chain.save_events(&store, EVENTS_UNTIL).await;
    for epoch in 3..=5 {
        chain.save_sent(&store, epoch).await;
    }
    // Heights before 33 go: epoch 6 is the first whose root two epochs before, at 35, is kept.
    store.prune(Duration::ZERO, 28).await.unwrap();
    assert_eq!(*store.bounds().await.unwrap().floor, 33);
    let mut builder = builder(&store, "me");
    builder.pass().await.unwrap();

    chain.assert_checkpoint(&store, 6).await;
    assert_eq!(table(&store, 3).await, None);
    for epoch in 4..=7 {
        chain.assert_built(&store, epoch).await;
    }

    chain.save(&store, 61..=80).await;
    store.prune(Duration::ZERO, 28).await.unwrap();
    assert_eq!(*store.bounds().await.unwrap().floor, 53);
    builder.pass().await.unwrap();

    chain.assert_checkpoint(&store, 8).await;
    for epoch in [4, 5] {
        assert_eq!(table(&store, epoch).await, None, "epoch {epoch}");
    }
    for epoch in 6..=9 {
        chain.assert_built(&store, epoch).await;
    }
}

/// A builder in a store that keeps a checkpoint but lacks the stake tables after it builds them
/// from the checkpoint and the events after it.
#[tokio::test]
async fn builds_from_the_checkpoint() {
    let chain = Chain::new(None);
    let store = memory_store();
    chain.save(&store, 0..=60).await;
    chain.save_events(&store, EVENTS_UNTIL).await;
    store.prune(Duration::ZERO, 28).await.unwrap();
    builder(&store, "first").pass().await.unwrap();
    store
        .forget_epochs_before(EpochNumber::new(8))
        .await
        .unwrap();

    // A new builder does not know what the first one built.
    builder(&store, "first").pass().await.unwrap();
    chain.assert_checkpoint(&store, 6).await;
    for epoch in 6..=7 {
        chain.assert_built(&store, epoch).await;
    }
}

/// On a network whose initial supply is known, a rebuilt epoch gets the block reward consensus
/// computes; one whose average block time needs a pruned root gets none.
#[tokio::test]
async fn rewards_known_networks() {
    let config = ChainConfig {
        chain_id: MAINNET_CHAIN_ID,
        stake_table_contract: Some(MAINNET_STAKE_TABLE_CONTRACT),
        ..Default::default()
    };
    let supply = known_initial_supply(config.chain_id, MAINNET_STAKE_TABLE_CONTRACT).unwrap();
    let chain = Chain::new(Some(config));
    let store = memory_store();
    chain.save(&store, 0..=60).await;
    chain.save_events(&store, EVENTS_UNTIL).await;
    builder(&store, "me").pass().await.unwrap();

    for epoch in 3..=7 {
        let root = chain
            .header(root_block_in_epoch(epoch - 2, EPOCH_HEIGHT))
            .await;
        let preceding = match epoch - 2 > FIRST_EPOCH + 2 {
            true => {
                let preceding = chain.header(root.height() - EPOCH_HEIGHT).await;
                Some(preceding.timestamp_millis_internal())
            },
            false => None,
        };
        let (validators, reward, ..) = membership_stake(&store, epoch).await;
        let expected = dynamic_block_reward(
            EpochNumber::new(epoch),
            &root,
            &validators,
            supply,
            preceding,
            EpochNumber::new(FIRST_EPOCH),
            EPOCH_HEIGHT,
        )
        .unwrap();
        assert_eq!(reward, Some(expected), "epoch {epoch}");
    }

    let store = memory_store();
    chain.save(&store, 0..=80).await;
    chain.save_events(&store, EVENTS_UNTIL).await;
    // Heights before 43 go: epoch 7's root two epochs before, at 45, is kept, the one before not.
    store.prune(Duration::ZERO, 38).await.unwrap();
    builder(&store, "me").pass().await.unwrap();
    let (_, reward, ..) = membership_stake(&store, 7).await;
    assert_eq!(reward, None);
    let (_, reward, ..) = membership_stake(&store, 8).await;
    assert!(reward.is_some());
}

/// A chain of epoch roots and L1 stake-table events.
///
/// Validator 0 registers at L1 block 50, validator 1 at 150, validator 0 exits at 250 and
/// validator 2 registers at 350. The root of epoch `k` has L1 block `k * L1_PER_EPOCH` finalized
/// and the hash of the stake table of epoch `k + 1`.
struct Chain {
    events: Vec<((u64, u64), StakeTableEvent)>,

    /// The chain config of every header; the mock one if none.
    config: Option<ChainConfig>,

    /// An epoch whose stake table the root before decides a wrong hash of.
    wrong_hash: Option<u64>,

    /// Whether the roots carry no hash of the next stake table.
    without_hashes: bool,
}

impl Chain {
    fn new(config: Option<ChainConfig>) -> Self {
        let mut rng = StdRng::seed_from_u64(7);
        let validators: Vec<_> = (0..3).map(|_| TestValidator::from_rng(&mut rng)).collect();
        let register = |v: &TestValidator| StakeTableEvent::RegisterV3(v.into());
        let delegate = |v: &TestValidator| {
            StakeTableEvent::Delegate(Delegated {
                delegator: Address::with_last_byte(9),
                validator: v.account,
                amount: U256::from(10u64).pow(U256::from(18)),
            })
        };
        let events = vec![
            ((50, 0), register(&validators[0])),
            ((50, 1), delegate(&validators[0])),
            ((150, 0), register(&validators[1])),
            ((150, 1), delegate(&validators[1])),
            (
                (250, 0),
                StakeTableEvent::Deregister((&validators[0]).into()),
            ),
            ((350, 0), register(&validators[2])),
            ((350, 1), delegate(&validators[2])),
        ];
        Self {
            events,
            config,
            wrong_hash: None,
            without_hashes: false,
        }
    }

    /// The stake-table state of `epoch`: the events up to its root two epochs before applied.
    fn state(&self, epoch: u64) -> StakeTableState {
        let mut state = StakeTableState::default();
        for ((block, _), event) in &self.events {
            if *block <= (epoch - 2) * L1_PER_EPOCH {
                state.apply_event(event.clone()).unwrap().unwrap();
            }
        }
        state
    }

    fn table(&self, epoch: u64) -> Vec<PeerConfig<espresso_types::SeqTypes>> {
        let set = ValidatorSet::from_state(&self.state(epoch), NEW_PROTOCOL_VERSION).unwrap();
        let scheme = consensus_scheme(set.protocol_version());
        set.active_validators()
            .values()
            .map(|v| peer_config(v, scheme).unwrap())
            .collect()
    }

    async fn header(&self, height: u64) -> Header {
        let mut header = item_at(height).await.proposal.block_header().clone();
        header.set_timestamp(height, height * 1000);
        if let Some(config) = &self.config {
            let mut json = serde_json::to_value(&header).unwrap();
            let config = ResolvableChainConfig::from(*config);
            json["fields"]["chain_config"] = serde_json::to_value(config).unwrap();
            header = serde_json::from_value(json).unwrap();
        }
        let root_of =
            (FIRST_EPOCH..=height).find(|&k| root_block_in_epoch(k, EPOCH_HEIGHT) == height);
        if let Some(k) = root_of {
            *header.l1_finalized_mut() = Some(L1BlockInfo {
                number: k * L1_PER_EPOCH,
                ..Default::default()
            });
            let next = k + 1;
            if next >= FIRST_EPOCH + 2 && !self.without_hashes {
                let mut hash = self.state(next).commit();
                if self.wrong_hash == Some(next) {
                    hash = StakeTableState::default().commit();
                }
                assert!(header.set_next_stake_table_hash(hash));
            }
        }
        header
    }

    async fn save(&self, store: &LocalStore, heights: std::ops::RangeInclusive<u64>) {
        for height in heights {
            let mut item: Item = item_at(height).await;
            *item.proposal.block_header_mut() = self.header(height).await;
            item.cert1.data.leaf_commit = item.proposal.commit();
            store.save_block(&item, &Parts::default()).await.unwrap();
        }
    }

    /// Saves the events up to L1 block `until`, as consensus sends them.
    async fn save_events(&self, store: &LocalStore, until: u64) {
        let events = self
            .events
            .iter()
            .filter(|((block, _), _)| *block <= until)
            .cloned()
            .collect();
        store.save_events(until, events).await.unwrap();
    }

    /// Saves the stake table and membership of `epoch` as consensus sends them.
    async fn save_sent(&self, store: &LocalStore, epoch: u64) {
        let state = self.state(epoch);
        let set = ValidatorSet::from_state(&state, NEW_PROTOCOL_VERSION).unwrap();
        let mut membership = EpochMembership::default();
        let validators = set.active_validators().clone();
        let scheme = consensus_scheme(set.protocol_version());
        membership.stake = Some((validators, None, Some(state.commit()), scheme));
        membership.validators = Some(set.all_validators().clone());
        let epoch = EpochNumber::new(epoch);
        store
            .save_stake_table(epoch, &self.table(*epoch))
            .await
            .unwrap();
        store.save_membership(epoch, membership).await.unwrap();
    }

    async fn assert_built(&self, store: &LocalStore, epoch: u64) {
        assert_eq!(
            table(store, epoch).await,
            Some(self.table(epoch)),
            "epoch {epoch}"
        );
        let state = self.state(epoch);
        let (validators, _, hash, scheme) = membership_stake(store, epoch).await;
        assert_eq!(hash, Some(state.commit()), "epoch {epoch}");
        let set = ValidatorSet::from_state(&state, NEW_PROTOCOL_VERSION).unwrap();
        assert_eq!(&validators, set.active_validators(), "epoch {epoch}");
        assert_eq!(
            scheme,
            consensus_scheme(set.protocol_version()),
            "epoch {epoch}"
        );
        let membership = store.membership(EpochNumber::new(epoch)).await.unwrap();
        assert_eq!(membership.validators.as_ref(), Some(set.all_validators()));
    }

    /// The store keeps the state of `epoch` as its checkpoint, and none of the events it
    /// replaces.
    async fn assert_checkpoint(&self, store: &LocalStore, epoch: u64) {
        let checkpoint = store.checkpoint().await.unwrap().unwrap();
        let l1_block = (epoch - 2) * L1_PER_EPOCH;
        let expected =
            store_api::Checkpoint::new(EpochNumber::new(epoch), l1_block, self.state(epoch));
        assert_eq!(checkpoint, expected);
        let events = store.events((0, 0), u64::MAX, 100).await.unwrap().events;
        let kept: Vec<_> = self
            .events
            .iter()
            .filter(|((block, _), _)| *block > l1_block)
            .cloned()
            .collect();
        assert_eq!(events, kept);
    }
}

fn builder(store: &LocalStore, holder: &str) -> StakeTableBuilder {
    let store: Arc<dyn Store> = Arc::new(store.clone());
    StakeTableBuilder::new(store, EPOCH_HEIGHT, FIRST_EPOCH, holder.into())
}

async fn table(
    store: &LocalStore,
    epoch: u64,
) -> Option<Vec<PeerConfig<espresso_types::SeqTypes>>> {
    store.stake_table(EpochNumber::new(epoch)).await.unwrap()
}

async fn membership_stake(store: &LocalStore, epoch: u64) -> espresso_types::traits::StakeTuple {
    let membership = store.membership(EpochNumber::new(epoch)).await.unwrap();
    membership
        .stake
        .unwrap_or_else(|| panic!("no stake of epoch {epoch}"))
}
