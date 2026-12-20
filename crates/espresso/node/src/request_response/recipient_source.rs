use std::{
    collections::{BTreeSet, HashSet},
    sync::Arc,
};

use anyhow::{Context, Result};
use async_trait::async_trait;
use espresso_types::{PubKey, SeqTypes, traits::SequencerPersistence};
use hotshot_new_protocol::network::Sender;
use hotshot_types::{
    data::EpochNumber,
    epoch_membership::{EpochMembership, EpochMembershipCoordinator},
    traits::{election::Membership, signature_key::SchemeId},
};
use request_response::recipient_source::RecipientSource as RecipientSourceTrait;
use tracing::debug;

use super::request::Request;
use crate::consensus_handle::ConsensusHandle;

#[derive(Clone)]
pub struct RecipientSource<P: SequencerPersistence> {
    pub consensus_handle: Arc<ConsensusHandle<SeqTypes, Arc<P>>>,
    /// A copy of the membership coordinator
    pub memberships: EpochMembershipCoordinator<SeqTypes>,
    /// The public key of the node
    pub public_key: PubKey,
    /// The node's SLH-DSA public key, when its private key holds an SLH-DSA secret.
    pub slh_dsa_key: Option<PubKey>,
    /// Keys of the validators active at the L1 finalized block at startup, held or not; responders
    /// are these and the keys of the consensus-epoch table that the network holds at request time,
    /// deduplicated, without self.
    pub l1_finalized_peers: Vec<PubKey>,
    /// The network, for the keys it holds at request time.
    pub network: Sender<SeqTypes>,
}

impl<P: SequencerPersistence> RecipientSource<P> {
    /// The scheme of the key this node names its requests by now (see [`request_scheme`]).
    pub async fn request_scheme(&self) -> SchemeId {
        request_scheme(&self.memberships, self.current_epoch().await)
    }

    async fn current_epoch(&self) -> EpochNumber {
        self.consensus_handle
            .current_epoch()
            .await
            .unwrap_or(EpochNumber::genesis())
    }

    /// This node's keys: its BLS key, and its SLH-DSA key when it holds an SLH-DSA secret.
    fn own_keys(&self) -> Vec<PubKey> {
        std::iter::once(self.public_key)
            .chain(self.slh_dsa_key)
            .collect()
    }
}

/// Implement the RecipientSourceTrait, which allows the request-response protocol to derive the
/// intended recipients for a given request
#[async_trait]
impl<P: SequencerPersistence> RecipientSourceTrait<Request, PubKey> for RecipientSource<P> {
    async fn get_expected_responders(&self, _request: &Request) -> Result<Vec<PubKey>> {
        let membership = responder_membership(&self.memberships, self.current_epoch().await)?;

        let table_keys = membership
            .stake_table()
            .map(|entry| entry.stake_table_entry.stake_key);
        Ok(responders(
            table_keys,
            &self.l1_finalized_peers,
            &self.network.peer_keys(),
            &self.own_keys(),
        ))
    }
}

/// The signature scheme of the stake table this node draws responders from at `current_epoch`
/// (see [`responder_membership`]); its requests are named by its key of that scheme. BLS when no
/// stake table is held.
pub(crate) fn request_scheme(
    memberships: &EpochMembershipCoordinator<SeqTypes>,
    current_epoch: EpochNumber,
) -> SchemeId {
    responder_membership(memberships, current_epoch)
        .map_or(SchemeId::Bls, |membership| membership.signature_scheme())
}

/// The `table_keys` and `l1_finalized_peers` that are in `held`, deduplicated, without `own_keys`.
fn responders(
    table_keys: impl Iterator<Item = PubKey>,
    l1_finalized_peers: &[PubKey],
    held: &HashSet<PubKey>,
    own_keys: &[PubKey],
) -> Vec<PubKey> {
    let keys: BTreeSet<PubKey> = table_keys
        .chain(l1_finalized_peers.iter().copied())
        .filter(|key| held.contains(key) && !own_keys.contains(key))
        .collect();
    keys.into_iter().collect()
}

/// The stake table to draw responders from: the current epoch's, else the previous epoch's, else
/// the newest one this node holds.
///
/// The newest covers a node whose consensus is below the epochs it holds tables for, such as one
/// started on an empty database at the genesis epoch. It always resolves, since the genesis pair is
/// never pruned. Without it every request fails before it is sent, including the ones catchup
/// makes to bring the node to the network's epoch.
fn responder_membership(
    memberships: &EpochMembershipCoordinator<SeqTypes>,
    current_epoch: EpochNumber,
) -> Result<EpochMembership<SeqTypes>> {
    let previous_epoch = EpochNumber::new(current_epoch.saturating_sub(1));
    let newest_epoch = memberships.membership().highest_known_epoch();
    [Some(current_epoch), Some(previous_epoch), newest_epoch]
        .into_iter()
        .flatten()
        .find_map(|epoch| {
            memberships
                .stake_table_for_epoch(epoch)
                .inspect_err(|err| debug!(%epoch, %err, "no stake table to draw responders from"))
                .ok()
        })
        .with_context(|| {
            format!(
                "no stake table for epoch {current_epoch}, epoch {previous_epoch} or the newest \
                 epoch held ({newest_epoch:?})"
            )
        })
}

#[cfg(test)]
mod tests {
    use alloy::primitives::U256;
    use espresso_types::{EpochCommittees, v0_3::Fetcher};
    use hotshot_example_types::storage_types::TestStorage;
    use hotshot_types::{
        PeerConfig, ValidatorConfig, ed448::Ed448PrivKey, hybrid::HybridPubKey,
        slh_dsa::SlhDsaPrivKey, traits::signature_key::SignatureKey,
    };

    use super::*;

    /// Decaf's first epoch, far above the genesis epoch.
    const FIRST_EPOCH: u64 = 1054;

    const EPOCH_HEIGHT: u64 = 100;

    const STAKERS: u64 = 4;

    fn key(i: u64) -> PubKey {
        PubKey::generated_from_seed_indexed([0; 32], i).0
    }

    #[test]
    fn responders_union_of_held_without_self() {
        let own = key(0);
        let table = [own, key(1), key(2)];
        let l1_finalized = [key(2), key(3), key(4), own];
        let held = HashSet::from([key(1), key(3), own]);

        let out = responders(table.into_iter(), &l1_finalized, &held, &[own]);

        let mut expected = vec![key(1), key(3)];
        expected.sort();
        assert_eq!(out, expected);
    }

    /// The post-quantum key (SLH-DSA and Ed448) of the participant with index `i`.
    fn slh_dsa_key(i: u8) -> PubKey {
        PubKey::Hybrid(HybridPubKey::new(
            SlhDsaPrivKey::from_seed(&[i + 1; 48])
                .expect("a seed of the right length")
                .public_key(),
            Ed448PrivKey::try_from(&[i + 1; Ed448PrivKey::LEN][..])
                .expect("a secret of the right length")
                .public_key(),
        ))
    }

    /// A node names its requests by its BLS key or by its post-quantum key, so neither is a
    /// responder.
    #[test]
    fn responders_leave_out_every_own_key() {
        let own = [key(0), slh_dsa_key(0)];
        let table = [own[1], slh_dsa_key(1), slh_dsa_key(2)];
        let l1_finalized = [own[0], key(1), key(3), own[1]];
        let held = HashSet::from([own[0], own[1], slh_dsa_key(1), key(1), key(3)]);

        let out = responders(table.into_iter(), &l1_finalized, &held, &own);

        let mut expected = vec![slh_dsa_key(1), key(1), key(3)];
        expected.sort();
        assert_eq!(out, expected);
    }

    #[test]
    fn responders_without_own_keys_are_every_held_key_once() {
        let table = [key(1), key(2), key(3)];
        let l1_finalized = [key(3), key(4), key(1)];
        let held = HashSet::from([key(1), key(3), key(4), key(5)]);

        let out = responders(table.into_iter(), &l1_finalized, &held, &[]);

        let mut expected = vec![key(1), key(3), key(4)];
        expected.sort();
        assert_eq!(out, expected);
    }

    /// A membership whose genesis stake table names its validators by their post-quantum keys,
    /// holding the stake tables for `FIRST_EPOCH` and the epoch after it.
    fn slh_dsa_memberships() -> EpochMembershipCoordinator<SeqTypes> {
        let peers: Vec<PeerConfig<SeqTypes>> = (0..STAKERS)
            .map(|i| {
                let config = ValidatorConfig::<SeqTypes>::generated_from_seed_indexed(
                    [7u8; 32],
                    i,
                    U256::from(100),
                    true,
                )
                .public_config();
                PeerConfig {
                    stake_table_entry: slh_dsa_key(i as u8).stake_table_entry(U256::from(100)),
                    ..config
                }
            })
            .collect();
        let committees = EpochCommittees::new(
            peers.clone(),
            peers,
            None,
            Fetcher::mock(),
            EPOCH_HEIGHT,
            EpochNumber::new(FIRST_EPOCH),
        )
        .expect("genesis without duplicate keys");
        EpochMembershipCoordinator::new(
            committees,
            std::num::NonZeroU64::new(EPOCH_HEIGHT).unwrap(),
            &TestStorage::default(),
        )
    }

    /// Requests drawn from a BLS stake table are BLS requests: of the current epoch's table, and
    /// of the newest table for a node below the first epoch.
    #[tokio::test]
    async fn request_scheme_of_a_bls_stake_table_is_bls() {
        let memberships = memberships();

        for epoch in [EpochNumber::new(FIRST_EPOCH), EpochNumber::genesis()] {
            assert_eq!(
                request_scheme(&memberships, epoch),
                SchemeId::Bls,
                "epoch {epoch}"
            );
        }
    }

    /// Requests drawn from an SLH-DSA stake table are SLH-DSA requests: of the current epoch's
    /// table, and of the newest table for a node below the first epoch.
    #[tokio::test]
    async fn request_scheme_of_an_slh_dsa_stake_table_is_slh_dsa() {
        let memberships = slh_dsa_memberships();
        let membership = responder_membership(&memberships, EpochNumber::new(FIRST_EPOCH)).unwrap();
        assert_eq!(
            membership.signature_scheme(),
            SchemeId::Hybrid,
            "setup: the stake table is an SLH-DSA table"
        );

        for epoch in [EpochNumber::new(FIRST_EPOCH), EpochNumber::genesis()] {
            assert_eq!(
                request_scheme(&memberships, epoch),
                SchemeId::Hybrid,
                "epoch {epoch}"
            );
        }
    }

    /// A membership holding the stake tables for `FIRST_EPOCH` and the epoch after it.
    fn memberships() -> EpochMembershipCoordinator<SeqTypes> {
        let peers: Vec<PeerConfig<SeqTypes>> = (0..STAKERS)
            .map(|i| {
                ValidatorConfig::<SeqTypes>::generated_from_seed_indexed(
                    [7u8; 32],
                    i,
                    U256::from(100),
                    true,
                )
                .public_config()
            })
            .collect();
        let committees = EpochCommittees::new(
            peers.clone(),
            peers,
            None,
            Fetcher::mock(),
            EPOCH_HEIGHT,
            EpochNumber::new(FIRST_EPOCH),
        )
        .expect("genesis without duplicate keys");
        EpochMembershipCoordinator::new(
            committees,
            std::num::NonZeroU64::new(EPOCH_HEIGHT).unwrap(),
            &TestStorage::default(),
        )
    }

    /// A node started on an empty database has consensus at the genesis epoch, below the first
    /// epoch, so neither that epoch nor the one before it has a stake table. Its responders must
    /// still come from the stake tables it holds, or every request fails before it is sent.
    #[tokio::test]
    async fn responders_before_the_first_epoch_come_from_the_newest_stake_table() {
        let membership = responder_membership(&memberships(), EpochNumber::genesis()).unwrap();

        assert_eq!(membership.epoch(), EpochNumber::new(FIRST_EPOCH + 1));
        assert_eq!(membership.stake_table().len(), STAKERS as usize);
    }

    #[tokio::test]
    async fn responders_come_from_the_current_epoch_when_its_stake_table_is_held() {
        let membership =
            responder_membership(&memberships(), EpochNumber::new(FIRST_EPOCH)).unwrap();

        assert_eq!(membership.epoch(), EpochNumber::new(FIRST_EPOCH));
    }
}
