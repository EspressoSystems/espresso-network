use anyhow::{Context, anyhow, ensure};
use committable::{Commitment, Committable};
use hotshot_types::{
    data::{Leaf2, ViewNumber},
    epoch_membership::EpochMembershipCoordinator,
    message::UpgradeLock,
    stake_table::StakeTableEntries,
    traits::node_implementation::NodeType,
    vote::{Certificate, HasViewNumber},
};

use crate::message::Certificate2;

/// Verify that a leaf is finalized by a new-protocol Certificate2.
///
/// `cert2` directly commits the newest leaf in `leaf_chain`, at the leaf's view
/// or, for an epoch's last block committed by a re-vote, a later one. By the indirect
/// commit rule, every ancestor of that leaf is finalized as well. This verifier
/// validates `cert2`, then walks backward through the certified leaf's parent
/// links until it finds `expected_height`.
///
/// View numbers are allowed to skip after timeouts, so the input may contain
/// leaves that are not on the certified ancestry path. Those leaves are ignored;
/// every accepted step must match the current leaf's justify QC, parent
/// commitment, and block height.
///
/// Only the signatures of `cert2` are checked. It finalizes the newest leaf, and
/// a leaf's commitment covers its parent commitment, so every ancestor is fixed
/// too. Any certificate inside a leaf may be in digest form, as the leaf's
/// commitment is the same.
///
/// So a chain that crosses an epoch boundary rests on the quorum of the cert2's
/// epoch alone. The peer picks that epoch, and nothing here consults the stake
/// table of the epoch of `expected_height`. This is an accepted trade-off:
/// checking the earlier epoch's justify QCs would need signatures that a peer
/// may have deleted.
pub async fn verify_new_protocol_leaf_chain<T: NodeType>(
    mut leaf_chain: Vec<Leaf2<T>>,
    coordinator: &EpochMembershipCoordinator<T>,
    expected_height: u64,
    upgrade_lock: &UpgradeLock<T>,
    cert2: Certificate2<T>,
) -> anyhow::Result<Leaf2<T>> {
    leaf_chain.sort_by_key(|l| l.view_number());
    leaf_chain.reverse();

    ensure!(!leaf_chain.is_empty(), "empty leaf chain");
    let newest = &leaf_chain[0];

    ensure!(
        cert2.view_number() > ViewNumber::genesis(),
        "cert2 must not be the genesis view"
    );
    // Verify cert2 against the leaf chain before spawning a catchup request for its stake table.
    ensure!(
        cert2.data.leaf_commit == newest.commit(),
        "cert2 does not match the newest leaf in the chain"
    );
    ensure!(
        cert2.data.block_number == newest.height(),
        "cert2 block number does not match the newest leaf"
    );
    // A re-vote certifies an epoch's last block again at a later view, so its
    // Cert2 is after the block's own view. No other block is voted on again.
    ensure!(
        cert2.view_number() >= newest.view_number(),
        "cert2 view is before the newest leaf's"
    );
    ensure!(
        cert2.view_number() == newest.view_number()
            || coordinator
                .epoch_length()
                .position(newest.height())
                .is_last(),
        "cert2 view is after the newest leaf's, which is not the last block of its epoch"
    );
    let epoch = coordinator.epoch_length().epoch_of(cert2.data.block_number);
    ensure!(
        cert2.data.epoch == epoch,
        "cert2 epoch {} does not match epoch {epoch} derived from its block number {}",
        cert2.data.epoch,
        cert2.data.block_number
    );

    let membership = coordinator
        .stake_table_for_epoch(epoch)
        .map_err(|err| anyhow!("no stake table available for epoch {epoch}: {err:?}"))?;
    let entries = StakeTableEntries::<T>::from_iter(membership.stake_table()).0;
    cert2.is_valid_cert(&entries, membership.success_threshold(), upgrade_lock)?;

    if newest.height() == expected_height {
        return Ok(newest.clone());
    }

    let mut current = newest;
    for leaf in leaf_chain[1..].iter() {
        let justify_qc = current.justify_qc();
        if justify_qc.view_number() != leaf.view_number()
            || justify_qc.data().leaf_commit != leaf.commit()
        {
            tracing::warn!(
                view = ?leaf.view_number(),
                expected_view = ?justify_qc.view_number(),
                "leaf is off the leafchain path; expected only after a view timeout"
            );
            continue;
        }
        ensure!(
            current.parent_commitment() == leaf.commit(),
            "current leaf parent commitment does not match parent leaf"
        );
        ensure!(
            leaf.height().checked_add(1) == Some(current.height()),
            "leaf heights do not chain"
        );
        let qc_epoch = coordinator.epoch_length().epoch_of(leaf.height());
        ensure!(
            justify_qc.data().epoch == Some(qc_epoch),
            "justify QC claims epoch {:?} but certifies the leaf at height {} in epoch {qc_epoch}",
            justify_qc.data().epoch,
            leaf.height()
        );
        if let Some(block_number) = justify_qc.data().block_number {
            ensure!(
                block_number == leaf.height(),
                "justify QC claims block number {block_number} but certifies the leaf at height {}",
                leaf.height()
            );
        }
        if leaf.height() == expected_height {
            return Ok(leaf.clone());
        }
        current = leaf;
    }

    Err(anyhow!(
        "expected height was not found in the cert2-finalized chain"
    ))
}

/// The most parts [`verify_new_protocol_leaf_chain_parts`] fetches to complete one cut chain.
///
/// A part that names a nearer finalized leaf ends the fetch early, so the cap matters only for a
/// long run with no cert2 stored anywhere, or for parts from a lying peer. Each part is at most one
/// message, so the cap also bounds the leaves one attempt holds. A chain that needs more fails the
/// attempt; whether a retry reaches another node depends on how the caller picks peers.
pub const MAX_LEAF_CHAIN_PARTS: usize = 32;

/// The most times [`verify_new_protocol_leaf_chain_parts`] tries to finish a cut chain at a
/// nearer final leaf.
pub const MAX_NEARER_CERT2_TRIES: usize = 2;

/// Verify a new-protocol leaf chain that may arrive in parts.
///
/// A responder whose chain does not fit in one message cuts it after its first leaves and
/// still ends it with the leaf `cert2` finalizes: `[expected_height ..= e] ++ [final]`.
/// `first_part` is such a response and `cert2` finalizes its last leaf. A whole chain is
/// verified by [`verify_new_protocol_leaf_chain`] and `fetch_part` is not called. For a cut
/// chain, `cert2` is first checked against the final leaf, and the first leaves are kept as far as
/// each links to the one before it. Then `fetch_part(h, parent)` asks for the chain from each
/// missing height `h`, where `parent` is the commitment of the leaf below `h`, at most
/// [`MAX_LEAF_CHAIN_PARTS`] times. The leaves of each part that link to the chain below the final
/// leaf are kept, and a part whose first leaf does not link fails the fetch. A fetcher should check
/// each answer with [`leaf_chain_continuing`], so that it skips such a part and uses another
/// answer. The assembled chain is then verified as a whole.
///
/// A part that links whole from `h` to a leaf below the final leaf comes from a node that holds a
/// cert2 for that leaf. Then `fetch_cert2` asks for it, and if the chain so far plus the part
/// verifies with it, that is the result. Otherwise the part is used as above. This switch is tried
/// at most [`MAX_NEARER_CERT2_TRIES`] times, because each try verifies the whole chain so far.
pub async fn verify_new_protocol_leaf_chain_parts<T, F, Fut, C, CFut>(
    mut first_part: Vec<Leaf2<T>>,
    coordinator: &EpochMembershipCoordinator<T>,
    expected_height: u64,
    upgrade_lock: &UpgradeLock<T>,
    cert2: Certificate2<T>,
    fetch_part: F,
    fetch_cert2: C,
) -> anyhow::Result<Leaf2<T>>
where
    T: NodeType,
    F: FnMut(u64, Commitment<Leaf2<T>>) -> Fut,
    Fut: Future<Output = anyhow::Result<Vec<Leaf2<T>>>>,
    C: FnMut(u64) -> CFut,
    CFut: Future<Output = anyhow::Result<Certificate2<T>>>,
{
    let run = consecutive_run(&first_part);
    if run == first_part.len() {
        return verify_new_protocol_leaf_chain(
            first_part,
            coordinator,
            expected_height,
            upgrade_lock,
            cert2,
        )
        .await;
    }

    let final_leaf = first_part
        .pop()
        .expect("a cut chain ends with its final leaf");
    // The first responder picks the final leaf, so check it before asking for parts up to it.
    verify_new_protocol_leaf_chain(
        vec![final_leaf.clone()],
        coordinator,
        final_leaf.height(),
        upgrade_lock,
        cert2.clone(),
    )
    .await
    .context("cert2 does not finalize the last leaf of the cut leaf chain")?;

    first_part.truncate(linked_prefix(&first_part));
    let mut chain = first_part;
    if let Some(leaf) = fetch_missing_parts(
        &mut chain,
        final_leaf.height(),
        coordinator,
        expected_height,
        upgrade_lock,
        fetch_part,
        fetch_cert2,
    )
    .await?
    {
        return Ok(leaf);
    }
    chain.push(final_leaf);

    verify_new_protocol_leaf_chain(chain, coordinator, expected_height, upgrade_lock, cert2).await
}

/// `part` if it can continue a chain whose last leaf has the commitment `parent`, at height `next`:
/// its first leaf is at `next` and names `parent` as its parent, and each later leaf of its run of
/// consecutive heights names the leaf before it. Leaves after that run, such as the final leaf of a
/// cut part, are not checked. This catches a part from another fork, not one built to link.
pub fn leaf_chain_continuing<T: NodeType>(
    next: u64,
    parent: Commitment<Leaf2<T>>,
    part: Vec<Leaf2<T>>,
) -> anyhow::Result<Vec<Leaf2<T>>> {
    let first = part
        .first()
        .with_context(|| format!("empty leaf chain for height {next}"))?;
    ensure!(
        first.height() == next,
        "leaf chain for height {next} starts at height {}",
        first.height()
    );
    let linked = linked_run(next, parent, &part);
    ensure!(
        linked == consecutive_run(&part),
        "the leaf at height {} of the leaf chain from height {next} does not link to the leaf \
         below it",
        next.saturating_add(linked as u64)
    );
    Ok(part)
}

/// Fetches the parts of a cut chain from the height after `chain` up to `final_height`, at most
/// [`MAX_LEAF_CHAIN_PARTS`] of them, and adds the leaves that link to `chain`. Returns the leaf at
/// `expected_height` when a part names a nearer final leaf the chain verifies with; that is tried
/// at most [`MAX_NEARER_CERT2_TRIES`] times.
async fn fetch_missing_parts<T, F, Fut, C, CFut>(
    chain: &mut Vec<Leaf2<T>>,
    final_height: u64,
    coordinator: &EpochMembershipCoordinator<T>,
    expected_height: u64,
    upgrade_lock: &UpgradeLock<T>,
    mut fetch_part: F,
    mut fetch_cert2: C,
) -> anyhow::Result<Option<Leaf2<T>>>
where
    T: NodeType,
    F: FnMut(u64, Commitment<Leaf2<T>>) -> Fut,
    Fut: Future<Output = anyhow::Result<Vec<Leaf2<T>>>>,
    C: FnMut(u64) -> CFut,
    CFut: Future<Output = anyhow::Result<Certificate2<T>>>,
{
    let mut parts = 0;
    let mut nearer_tries = 0;
    while let Some((next, parent)) = chain
        .last()
        .and_then(|leaf| Some((leaf.height().checked_add(1)?, leaf.commit())))
        .filter(|&(next, _)| next < final_height)
    {
        ensure!(
            parts < MAX_LEAF_CHAIN_PARTS,
            "the leaf chain from height {expected_height} needs more than {MAX_LEAF_CHAIN_PARTS} \
             parts"
        );
        parts += 1;
        let part = fetch_part(next, parent)
            .await
            .with_context(|| format!("failed to fetch the leaf chain from height {next}"))?;
        let linked = linked_run(next, parent, &part);
        ensure!(
            linked > 0,
            "the leaf chain from height {next} does not continue the chain"
        );
        if nearer_tries < MAX_NEARER_CERT2_TRIES
            && let Some(nearer) = (linked == part.len())
                .then(|| part[linked - 1].height())
                .filter(|&end| end < final_height)
        {
            nearer_tries += 1;
            if let Some(leaf) = finish_at_nearer_leaf(
                chain,
                &part,
                nearer,
                coordinator,
                expected_height,
                upgrade_lock,
                &mut fetch_cert2,
            )
            .await
            {
                return Ok(Some(leaf));
            }
        }
        chain.extend(
            part.into_iter()
                .take(linked)
                .take_while(|leaf| leaf.height() < final_height),
        );
    }
    Ok(None)
}

/// The leaf at `expected_height` when `fetch_cert2` gives a cert2 for the leaf at `nearer`, the
/// last leaf of `part`, and `chain` followed by `part` verifies with it.
async fn finish_at_nearer_leaf<T, C, CFut>(
    chain: &[Leaf2<T>],
    part: &[Leaf2<T>],
    nearer: u64,
    coordinator: &EpochMembershipCoordinator<T>,
    expected_height: u64,
    upgrade_lock: &UpgradeLock<T>,
    fetch_cert2: &mut C,
) -> Option<Leaf2<T>>
where
    T: NodeType,
    C: FnMut(u64) -> CFut,
    CFut: Future<Output = anyhow::Result<Certificate2<T>>>,
{
    let cert2 = fetch_cert2(nearer)
        .await
        .inspect_err(|err| tracing::debug!(nearer, "no cert2 for the nearer final leaf: {err:#}"))
        .ok()?;
    let candidate = chain.iter().chain(part).cloned().collect();
    verify_new_protocol_leaf_chain(candidate, coordinator, expected_height, upgrade_lock, cert2)
        .await
        .inspect_err(|err| tracing::debug!(nearer, "nearer final leaf rejected: {err:#}"))
        .ok()
}

/// The number of leading leaves of `leaves` that link to a leaf with the commitment `parent` at
/// height `next - 1`: each at the next height and naming the leaf before it as its parent.
fn linked_run<T: NodeType>(next: u64, parent: Commitment<Leaf2<T>>, leaves: &[Leaf2<T>]) -> usize {
    let mut below = (next, parent);
    leaves
        .iter()
        .take_while(|leaf| {
            let links = leaf.height() == below.0 && leaf.parent_commitment() == below.1;
            below = (leaf.height().saturating_add(1), leaf.commit());
            links
        })
        .count()
}

/// The number of leading leaves of `leaves` that each link to the leaf before them.
fn linked_prefix<T: NodeType>(leaves: &[Leaf2<T>]) -> usize {
    leaves.split_first().map_or(0, |(first, rest)| {
        1 + linked_run(first.height().saturating_add(1), first.commit(), rest)
    })
}

/// The number of leading leaves whose heights follow each other.
fn consecutive_run<T: NodeType>(leaves: &[Leaf2<T>]) -> usize {
    let steps = leaves
        .windows(2)
        .take_while(|pair| pair[0].height().checked_add(1) == Some(pair[1].height()))
        .count();
    leaves.len().min(steps + 1)
}

#[cfg(test)]
mod test {
    use std::{collections::BTreeMap, marker::PhantomData};

    use alloy::primitives::U256;
    use committable::Commitment;
    use hotshot_example_types::{
        block_types::{TestBlockHeader, TestMetadata},
        dual_key::{dual_key_validator, switching_membership},
        membership::{
            TestableMembership, static_committee::StaticStakeTable,
            strict_membership::StrictMembership,
        },
        node_types::{TestTypes, TestTypesDualKey},
        storage_types::TestStorage,
    };
    use hotshot_types::{
        PeerConfig,
        consensus_pub_key::ConsensusPubKey,
        consensus_signature::ConsensusQc,
        data::{
            EpochNumber, QuorumProposal2, QuorumProposalWrapper, VidCommitment,
            ViewChangeEvidence2, digest_form::HasDigestForm, strip::StripSignatures,
        },
        signature_key::{BLSPubKey, SchnorrPubKey},
        simple_certificate::{
            LatestTimeoutSignatures, QuorumCertificate2, SimpleCertificate, Threshold,
            TimeoutCertificate3, TimeoutSignatures,
        },
        simple_vote::{
            NextEpochQuorumData2, QuorumData2, TimeoutData2, UpgradeProposalData,
            VersionedVoteData, ViewSyncFinalizeData2, Vote2Data, Voteable,
        },
        stake_table::{StakeTableEntry, supermajority_threshold},
        traits::signature_key::{SchemeId, SignatureKey},
        utils::{BuilderCommitment, verify_leaf_chain},
    };
    use versions::{EPOCH_VERSION, NEW_PROTOCOL_VERSION, Upgrade};

    use super::*;
    use crate::tests::common::certs::slh_dsa_certificate_forms;

    const EPOCH_HEIGHT: u64 = 10;

    type PrivKey = <BLSPubKey as SignatureKey>::PrivateKey;
    type Quorum = (Vec<PrivKey>, Vec<PeerConfig<TestTypes>>);

    fn quorum(indexes: std::ops::Range<u64>) -> Quorum {
        indexes
            .map(|i| {
                let (stake_key, priv_key) =
                    BLSPubKey::generated_from_seed_indexed(Default::default(), i);
                (
                    priv_key,
                    PeerConfig::<TestTypes> {
                        stake_table_entry: StakeTableEntry {
                            stake_key,
                            stake_amount: U256::from(1),
                        },
                        state_ver_key: Default::default(),
                        connect_info: None,
                    },
                )
            })
            .unzip()
    }

    /// A coordinator over a membership whose quorum is `quorum1` in epoch 1
    /// and `quorum2` in epoch 2; no later epoch has a stake table.
    fn coordinator(
        (_, peers1): &Quorum,
        (_, peers2): &Quorum,
    ) -> EpochMembershipCoordinator<TestTypes> {
        let membership =
            StrictMembership::<TestTypes, StaticStakeTable<BLSPubKey, SchnorrPubKey>>::new(
                peers1.clone(),
                peers1.clone(),
                peers1[0].stake_table_entry.stake_key,
                EPOCH_HEIGHT,
                EpochNumber::new(1),
            );
        membership.add_quorum_committee(EpochNumber::new(2), peers2.clone());
        EpochMembershipCoordinator::new(
            membership,
            std::num::NonZeroU64::new(EPOCH_HEIGHT).unwrap(),
            &TestStorage::<TestTypes>::default(),
        )
    }

    fn sign((keys, peers): &Quorum, msg: &[u8]) -> <BLSPubKey as SignatureKey>::QcType {
        let entries: Vec<_> = peers.iter().map(|p| p.stake_table_entry.clone()).collect();
        let total: U256 = entries.iter().map(|e| e.stake_amount).sum();
        let pp = BLSPubKey::public_parameter(&entries, supermajority_threshold(total));
        let sigs: BTreeMap<_, _> = keys
            .iter()
            .map(|key| BLSPubKey::sign(key, msg, SchemeId::Bls).unwrap())
            .enumerate()
            .collect();
        BLSPubKey::assemble(&pp, &sigs).unwrap()
    }

    fn signed_qc(
        data: QuorumData2<TestTypes>,
        view: u64,
        quorum: &Quorum,
        upgrade_lock: &UpgradeLock<TestTypes>,
    ) -> QuorumCertificate2<TestTypes> {
        let view = ViewNumber::new(view);
        let commit = VersionedVoteData::new_infallible(data, view, upgrade_lock).commit();
        QuorumCertificate2::create_signed_certificate(
            commit,
            data,
            sign(quorum, commit.as_ref()),
            view,
        )
    }

    fn signed_cert2(
        data: Vote2Data<TestTypes>,
        view: u64,
        quorum: &Quorum,
        upgrade_lock: &UpgradeLock<TestTypes>,
    ) -> Certificate2<TestTypes> {
        let view = ViewNumber::new(view);
        let commit = VersionedVoteData::new_infallible(data.clone(), view, upgrade_lock).commit();
        Certificate2::create_signed_certificate(commit, data, sign(quorum, commit.as_ref()), view)
    }

    fn make_leaf(
        height: u64,
        view: u64,
        epoch: u64,
        justify_qc: QuorumCertificate2<TestTypes>,
        version: vbs::version::Version,
    ) -> Leaf2<TestTypes> {
        make_leaf_with(height, view, epoch, justify_qc, version, |_| ())
    }

    /// [`make_leaf`], after `edit` changed the leaf's proposal.
    fn make_leaf_with<T: NodeType<BlockHeader = TestBlockHeader>>(
        height: u64,
        view: u64,
        epoch: u64,
        justify_qc: QuorumCertificate2<T>,
        version: vbs::version::Version,
        edit: impl FnOnce(&mut QuorumProposal2<T>),
    ) -> Leaf2<T> {
        let mut proposal = QuorumProposal2 {
            block_header: TestBlockHeader {
                block_number: height,
                payload_commitment: VidCommitment::default(),
                builder_commitment: BuilderCommitment::from_bytes([]),
                metadata: TestMetadata {
                    num_transactions: 0,
                },
                timestamp: 0,
                timestamp_millis: 0,
                random: 0,
                version,
                parent_leaf_commitment: justify_qc.data().leaf_commit.into(),
            },
            view_number: ViewNumber::new(view),
            epoch: Some(EpochNumber::new(epoch)),
            justify_qc,
            next_epoch_justify_qc: None,
            upgrade_certificate: None,
            view_change_evidence: None,
            next_drb_result: None,
            state_cert: None,
        };
        edit(&mut proposal);
        Leaf2::from_quorum_proposal(&QuorumProposalWrapper { proposal })
    }

    /// A legacy 3-chain deciding the last block of `epoch` (epoch height 10), where consecutive
    /// epochs have disjoint quorums. The QC on the first block of `epoch + 1` is signed by
    /// `deciding_quorum`; every other QC is signed by `epoch_quorum`.
    fn boundary_3_chain(
        epoch: u64,
        epoch_quorum: &Quorum,
        deciding_quorum: &Quorum,
        upgrade_lock: &UpgradeLock<TestTypes>,
    ) -> Vec<Leaf2<TestTypes>> {
        let last = epoch * EPOCH_HEIGHT;
        let parent_qc = signed_qc(
            QuorumData2 {
                leaf_commit: Commitment::from_raw([9; 32]),
                epoch: Some(EpochNumber::new(epoch)),
                block_number: Some(last - 1),
            },
            last - 1,
            epoch_quorum,
            upgrade_lock,
        );
        let last_leaf = make_leaf(last, last, epoch, parent_qc, EPOCH_VERSION);
        let last_qc = signed_qc(
            QuorumData2 {
                leaf_commit: Committable::commit(&last_leaf),
                epoch: Some(EpochNumber::new(epoch)),
                block_number: Some(last),
            },
            last,
            epoch_quorum,
            upgrade_lock,
        );
        let boundary_leaf = make_leaf(last + 1, last + 1, epoch + 1, last_qc, EPOCH_VERSION);
        let boundary_qc = signed_qc(
            QuorumData2 {
                leaf_commit: Committable::commit(&boundary_leaf),
                epoch: Some(EpochNumber::new(epoch + 1)),
                block_number: Some(last + 1),
            },
            last + 1,
            deciding_quorum,
            upgrade_lock,
        );
        let deciding_leaf = make_leaf(last + 2, last + 2, epoch + 1, boundary_qc, EPOCH_VERSION);
        vec![last_leaf, boundary_leaf, deciding_leaf]
    }

    /// A self-consistent 3-chain starting at `first_height`, entirely within `epoch`, with
    /// every QC signed by `epoch_quorum`.
    fn same_epoch_3_chain(
        first_height: u64,
        epoch: u64,
        epoch_quorum: &Quorum,
        upgrade_lock: &UpgradeLock<TestTypes>,
    ) -> Vec<Leaf2<TestTypes>> {
        legacy_3_chain(
            first_height,
            epoch,
            Some(EpochNumber::new(epoch)),
            epoch_quorum,
            upgrade_lock,
        )
    }

    /// Like [`same_epoch_3_chain`], but every QC claims `qc_epoch`, as the QCs formed before
    /// epochs were enabled claim none.
    fn legacy_3_chain(
        first_height: u64,
        epoch: u64,
        qc_epoch: Option<EpochNumber>,
        epoch_quorum: &Quorum,
        upgrade_lock: &UpgradeLock<TestTypes>,
    ) -> Vec<Leaf2<TestTypes>> {
        let parent_qc = signed_qc(
            QuorumData2 {
                leaf_commit: Commitment::from_raw([9; 32]),
                epoch: qc_epoch,
                block_number: Some(first_height - 1),
            },
            first_height - 1,
            epoch_quorum,
            upgrade_lock,
        );
        let mut chain = vec![make_leaf(
            first_height,
            first_height,
            epoch,
            parent_qc,
            EPOCH_VERSION,
        )];
        for height in first_height + 1..first_height + 3 {
            let qc = signed_qc(
                QuorumData2 {
                    leaf_commit: Committable::commit(chain.last().unwrap()),
                    epoch: qc_epoch,
                    block_number: Some(height - 1),
                },
                height - 1,
                epoch_quorum,
                upgrade_lock,
            );
            chain.push(make_leaf(height, height, epoch, qc, EPOCH_VERSION));
        }
        chain
    }

    /// A 3-chain deciding the last leaf of an epoch contains a QC signed by the next epoch's
    /// quorum; it must be verified against that quorum's stake table.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_across_epoch_boundary() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = UpgradeLock::<TestTypes>::new(Upgrade::trivial(EPOCH_VERSION));

        let chain = boundary_3_chain(1, &quorum1, &quorum2, &upgrade_lock);
        let expected = Committable::commit(&chain[0]);

        let coordinator = coordinator(&quorum1, &quorum2);
        let leaf = verify_leaf_chain(chain, &coordinator, 10, &upgrade_lock)
            .await
            .unwrap();
        assert_eq!(Committable::commit(&leaf), expected);
    }

    /// A QC claiming epoch 2 in its signed payload but signed by epoch 1's quorum must fail
    /// verification against epoch 2's stake table.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_boundary_qc_wrong_quorum() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = UpgradeLock::<TestTypes>::new(Upgrade::trivial(EPOCH_VERSION));

        let chain = boundary_3_chain(1, &quorum1, &quorum1, &upgrade_lock);

        let coordinator = coordinator(&quorum1, &quorum2);
        verify_leaf_chain(chain, &coordinator, 10, &upgrade_lock)
            .await
            .unwrap_err();
    }

    /// A fully self-consistent chain deciding a height in epoch 2 whose QCs claim — and are
    /// genuinely signed by — epoch 1's quorum must be rejected: the signed epoch only binds a
    /// QC to the claimed epoch's quorum, so accepting any claimed epoch would let a stale
    /// quorum forge chains for later heights.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_rejects_stale_epoch_quorum() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = UpgradeLock::<TestTypes>::new(Upgrade::trivial(EPOCH_VERSION));

        let chain = same_epoch_3_chain(20, 1, &quorum1, &upgrade_lock);

        let coordinator = coordinator(&quorum1, &quorum2);
        let err = verify_leaf_chain(chain, &coordinator, 20, &upgrade_lock)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("claims epoch"), "{err:#}");
    }

    /// A boundary chain whose deciding QC belongs to an epoch with no available stake table
    /// must fail verification instead of falling back to another epoch's table.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_missing_next_epoch_stake_table() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = UpgradeLock::<TestTypes>::new(Upgrade::trivial(EPOCH_VERSION));

        let chain = boundary_3_chain(2, &quorum2, &quorum2, &upgrade_lock);

        let coordinator = coordinator(&quorum1, &quorum2);
        let err = verify_leaf_chain(chain, &coordinator, 20, &upgrade_lock)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("no stake table available"),
            "{err:#}"
        );
    }

    /// QCs formed before epochs were enabled claim no epoch. Up to the first epoch they are
    /// verified against the genesis stake table, which the first epoch runs on as well.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_accepts_pre_epoch_qcs() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = UpgradeLock::<TestTypes>::new(Upgrade::trivial(EPOCH_VERSION));

        let chain = legacy_3_chain(3, 1, None, &quorum1, &upgrade_lock);
        let expected = Committable::commit(&chain[0]);

        let coordinator = coordinator(&quorum1, &quorum2);
        let leaf = verify_leaf_chain(chain, &coordinator, 3, &upgrade_lock)
            .await
            .unwrap();
        assert_eq!(Committable::commit(&leaf), expected);
    }

    /// A QC claiming no epoch is still checked against the genesis quorum's signatures.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_pre_epoch_qc_wrong_quorum() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = UpgradeLock::<TestTypes>::new(Upgrade::trivial(EPOCH_VERSION));

        let chain = legacy_3_chain(3, 1, None, &quorum2, &upgrade_lock);

        let coordinator = coordinator(&quorum1, &quorum2);
        verify_leaf_chain(chain, &coordinator, 3, &upgrade_lock)
            .await
            .unwrap_err();
    }

    /// Past the first epoch every QC must claim its epoch: a QC claiming none, genuinely
    /// signed by the genesis quorum, must not certify a height the epoch 2 quorum owns.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_rejects_pre_epoch_qcs_after_first_epoch() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = UpgradeLock::<TestTypes>::new(Upgrade::trivial(EPOCH_VERSION));

        let chain = legacy_3_chain(13, 2, None, &quorum1, &upgrade_lock);

        let coordinator = coordinator(&quorum1, &quorum2);
        let err = verify_leaf_chain(chain, &coordinator, 13, &upgrade_lock)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("claims no epoch"), "{err:#}");
    }

    /// A new-protocol leaf range deciding the last block of `epoch`, finalized by a cert2 on
    /// the first block of `epoch + 1`, signed by `cert2_quorum`.
    fn boundary_cert2_chain(
        epoch: u64,
        epoch_quorum: &Quorum,
        cert2_quorum: &Quorum,
        upgrade_lock: &UpgradeLock<TestTypes>,
    ) -> (Vec<Leaf2<TestTypes>>, Certificate2<TestTypes>) {
        let last = epoch * EPOCH_HEIGHT;
        let parent_qc = signed_qc(
            QuorumData2 {
                leaf_commit: Commitment::from_raw([9; 32]),
                epoch: Some(EpochNumber::new(epoch)),
                block_number: Some(last - 1),
            },
            last - 1,
            epoch_quorum,
            upgrade_lock,
        );
        let last_leaf = make_leaf(last, last, epoch, parent_qc, NEW_PROTOCOL_VERSION);
        let last_qc = signed_qc(
            QuorumData2 {
                leaf_commit: Committable::commit(&last_leaf),
                epoch: Some(EpochNumber::new(epoch)),
                block_number: Some(last),
            },
            last,
            epoch_quorum,
            upgrade_lock,
        );
        let boundary_leaf = make_leaf(last + 1, last + 1, epoch + 1, last_qc, NEW_PROTOCOL_VERSION);
        let cert2 = signed_cert2(
            Vote2Data {
                leaf_commit: Committable::commit(&boundary_leaf),
                epoch: EpochNumber::new(epoch + 1),
                block_number: last + 1,
            },
            last + 1,
            cert2_quorum,
            upgrade_lock,
        );
        (vec![last_leaf, boundary_leaf], cert2)
    }

    /// A cert2 finalizing the last leaf of an epoch may be produced in the next epoch, and must be
    /// verified against the next epoch's stake table.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_new_protocol_leaf_chain_across_epoch_boundary() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = UpgradeLock::<TestTypes>::new(Upgrade::trivial(NEW_PROTOCOL_VERSION));

        let (chain, cert2) = boundary_cert2_chain(1, &quorum1, &quorum2, &upgrade_lock);
        let expected = Committable::commit(&chain[0]);

        let coordinator = coordinator(&quorum1, &quorum2);
        let leaf = verify_new_protocol_leaf_chain(chain, &coordinator, 10, &upgrade_lock, cert2)
            .await
            .unwrap();
        assert_eq!(Committable::commit(&leaf), expected);
    }

    /// A chain that crosses an epoch boundary rests on the quorum of the cert2's epoch alone: the
    /// justify QC of the earlier epoch's last leaf is not checked against that epoch's stake table.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_new_protocol_leaf_chain_across_epoch_boundary_rests_on_cert2_epoch() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = UpgradeLock::<TestTypes>::new(Upgrade::trivial(NEW_PROTOCOL_VERSION));

        // Epoch 2's quorum signs everything, the justify QCs of epoch 1 included.
        let (chain, cert2) = boundary_cert2_chain(1, &quorum2, &quorum2, &upgrade_lock);
        let expected = Committable::commit(&chain[0]);

        let coordinator = coordinator(&quorum1, &quorum2);
        let leaf = verify_new_protocol_leaf_chain(chain, &coordinator, 10, &upgrade_lock, cert2)
            .await
            .unwrap();
        assert_eq!(Committable::commit(&leaf), expected);
    }

    /// A cert2 claiming epoch 2 in its signed payload but signed by epoch 1's quorum must fail
    /// verification against epoch 2's stake table.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_new_protocol_leaf_chain_wrong_quorum() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = UpgradeLock::<TestTypes>::new(Upgrade::trivial(NEW_PROTOCOL_VERSION));

        let (chain, cert2) = boundary_cert2_chain(1, &quorum1, &quorum1, &upgrade_lock);

        let coordinator = coordinator(&quorum1, &quorum2);
        verify_new_protocol_leaf_chain(chain, &coordinator, 10, &upgrade_lock, cert2)
            .await
            .unwrap_err();
    }

    /// A cert2 belonging to an epoch with no available stake table must fail verification
    /// instead of falling back to another epoch's table.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_new_protocol_leaf_chain_missing_next_epoch_stake_table() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = UpgradeLock::<TestTypes>::new(Upgrade::trivial(NEW_PROTOCOL_VERSION));

        let (chain, cert2) = boundary_cert2_chain(2, &quorum2, &quorum2, &upgrade_lock);

        let coordinator = coordinator(&quorum1, &quorum2);
        let err = verify_new_protocol_leaf_chain(chain, &coordinator, 20, &upgrade_lock, cert2)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("no stake table available"),
            "{err:#}"
        );
    }

    /// The last leaf of `epoch` at its own view, with a parent QC signed by
    /// `epoch_quorum`, and a cert2 over it at `cert2_view`.
    fn last_leaf_with_cert2(
        epoch: u64,
        cert2_view: u64,
        epoch_quorum: &Quorum,
        upgrade_lock: &UpgradeLock<TestTypes>,
    ) -> (Leaf2<TestTypes>, Certificate2<TestTypes>) {
        let last = epoch * EPOCH_HEIGHT;
        let parent_qc = signed_qc(
            QuorumData2 {
                leaf_commit: Commitment::from_raw([9; 32]),
                epoch: Some(EpochNumber::new(epoch)),
                block_number: Some(last - 1),
            },
            last - 1,
            epoch_quorum,
            upgrade_lock,
        );
        let leaf = make_leaf(last, last, epoch, parent_qc, NEW_PROTOCOL_VERSION);
        let cert2 = signed_cert2(
            Vote2Data {
                leaf_commit: Committable::commit(&leaf),
                epoch: EpochNumber::new(epoch),
                block_number: last,
            },
            cert2_view,
            epoch_quorum,
            upgrade_lock,
        );
        (leaf, cert2)
    }

    /// An epoch's last block committed by a re-vote has its cert2 at a later view
    /// than its own, and catch-up must still accept it.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_new_protocol_leaf_chain_revote_cert2() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = UpgradeLock::<TestTypes>::new(Upgrade::trivial(NEW_PROTOCOL_VERSION));

        let (leaf, cert2) = last_leaf_with_cert2(1, EPOCH_HEIGHT + 2, &quorum1, &upgrade_lock);
        let expected = Committable::commit(&leaf);

        let coordinator = coordinator(&quorum1, &quorum2);
        let verified = verify_new_protocol_leaf_chain(
            vec![leaf],
            &coordinator,
            EPOCH_HEIGHT,
            &upgrade_lock,
            cert2,
        )
        .await
        .unwrap();
        assert_eq!(Committable::commit(&verified), expected);
    }

    /// Only an epoch's last block is voted on again, so a cert2 after the view of
    /// any other block, or before the view of the block, is rejected.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_new_protocol_leaf_chain_cert2_view_mismatch() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = UpgradeLock::<TestTypes>::new(Upgrade::trivial(NEW_PROTOCOL_VERSION));
        let coordinator = coordinator(&quorum1, &quorum2);

        let (chain, _) = boundary_cert2_chain(1, &quorum1, &quorum2, &upgrade_lock);
        let first = &chain[1];
        let later = signed_cert2(
            Vote2Data {
                leaf_commit: Committable::commit(first),
                epoch: EpochNumber::new(2),
                block_number: first.height(),
            },
            *first.view_number() + 1,
            &quorum2,
            &upgrade_lock,
        );
        let err = verify_new_protocol_leaf_chain(
            vec![first.clone()],
            &coordinator,
            first.height(),
            &upgrade_lock,
            later,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not the last block"), "{err:#}");

        let (leaf, earlier) = last_leaf_with_cert2(1, EPOCH_HEIGHT - 1, &quorum1, &upgrade_lock);
        let err = verify_new_protocol_leaf_chain(
            vec![leaf],
            &coordinator,
            EPOCH_HEIGHT,
            &upgrade_lock,
            earlier,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("before the newest leaf"),
            "{err:#}"
        );
    }

    type Part = anyhow::Result<Vec<Leaf2<TestTypes>>>;

    /// The epoch of the block at `height`.
    fn epoch_of(height: u64) -> u64 {
        height.div_ceil(EPOCH_HEIGHT)
    }

    /// `quorum1` for epoch 1, `quorum2` for epoch 2.
    fn quorum_of<'a>(epoch: u64, quorum1: &'a Quorum, quorum2: &'a Quorum) -> &'a Quorum {
        match epoch {
            1 => quorum1,
            2 => quorum2,
            _ => panic!("no quorum for epoch {epoch}"),
        }
    }

    /// A valid chain of new-protocol leaves at `heights`, each at the view of its height, and a
    /// cert2 finalizing its last leaf. Each leaf's justify QC certifies the leaf below it, and the
    /// first leaf's certifies `parent`. Every QC and the cert2 are signed by the quorum of the
    /// epoch of the block they certify: `quorum1` in epoch 1, `quorum2` in epoch 2.
    fn cert2_chain(
        heights: std::ops::RangeInclusive<u64>,
        parent: Commitment<Leaf2<TestTypes>>,
        quorum1: &Quorum,
        quorum2: &Quorum,
        upgrade_lock: &UpgradeLock<TestTypes>,
    ) -> (Vec<Leaf2<TestTypes>>, Certificate2<TestTypes>) {
        let mut parent = parent;
        let mut chain = vec![];
        for height in heights {
            let parent_height = height - 1;
            let parent_epoch = epoch_of(parent_height);
            let justify_qc = signed_qc(
                QuorumData2 {
                    leaf_commit: parent,
                    epoch: Some(EpochNumber::new(parent_epoch)),
                    block_number: Some(parent_height),
                },
                parent_height,
                quorum_of(parent_epoch, quorum1, quorum2),
                upgrade_lock,
            );
            let leaf = make_leaf(
                height,
                height,
                epoch_of(height),
                justify_qc,
                NEW_PROTOCOL_VERSION,
            );
            parent = Committable::commit(&leaf);
            chain.push(leaf);
        }
        let last = chain.last().unwrap();
        let epoch = epoch_of(last.height());
        let cert2 = signed_cert2(
            Vote2Data {
                leaf_commit: Committable::commit(last),
                epoch: EpochNumber::new(epoch),
                block_number: last.height(),
            },
            last.height(),
            quorum_of(epoch, quorum1, quorum2),
            upgrade_lock,
        );
        (chain, cert2)
    }

    /// A [`cert2_chain`] whose first leaf certifies a fixed parent.
    fn valid_chain(
        heights: std::ops::RangeInclusive<u64>,
        quorum1: &Quorum,
        quorum2: &Quorum,
        upgrade_lock: &UpgradeLock<TestTypes>,
    ) -> (Vec<Leaf2<TestTypes>>, Certificate2<TestTypes>) {
        cert2_chain(
            heights,
            Commitment::from_raw([9; 32]),
            quorum1,
            quorum2,
            upgrade_lock,
        )
    }

    /// The leaves of `chain` at `heights`, in that order.
    fn leaves_at(
        chain: &[Leaf2<TestTypes>],
        heights: impl IntoIterator<Item = u64>,
    ) -> Vec<Leaf2<TestTypes>> {
        heights
            .into_iter()
            .map(|height| {
                chain
                    .iter()
                    .find(|leaf| leaf.height() == height)
                    .unwrap_or_else(|| panic!("no leaf at height {height}"))
                    .clone()
            })
            .collect()
    }

    /// A responder's cut response from `from` that fits `per_part` leaves below the last leaf of
    /// `chain`: those leaves, then the last leaf.
    fn cut_part(chain: &[Leaf2<TestTypes>], from: u64, per_part: usize) -> Vec<Leaf2<TestTypes>> {
        let (final_leaf, run) = chain.split_last().unwrap();
        let mut part: Vec<_> = run
            .iter()
            .filter(|leaf| leaf.height() >= from)
            .take(per_part)
            .cloned()
            .collect();
        part.push(final_leaf.clone());
        part
    }

    /// A `fetch_part` that answers with `serve` and records each height it is asked for.
    fn recording<'a>(
        calls: &'a mut Vec<u64>,
        mut serve: impl FnMut(u64) -> Part + 'a,
    ) -> impl FnMut(u64, Commitment<Leaf2<TestTypes>>) -> std::future::Ready<Part> + 'a {
        move |from, _parent| {
            calls.push(from);
            std::future::ready(serve(from))
        }
    }

    /// The height and the parent a `fetch_part` is asked for.
    type PartCall = (u64, Commitment<Leaf2<TestTypes>>);

    /// A `fetch_part` that answers with `serve` and records each height and parent it is asked
    /// for.
    fn recording_parents<'a>(
        calls: &'a mut Vec<PartCall>,
        mut serve: impl FnMut(u64) -> Part + 'a,
    ) -> impl FnMut(u64, Commitment<Leaf2<TestTypes>>) -> std::future::Ready<Part> + 'a {
        move |from, parent| {
            calls.push((from, parent));
            std::future::ready(serve(from))
        }
    }

    /// The heights of `calls`, in order.
    fn heights_of(calls: &[PartCall]) -> Vec<u64> {
        calls.iter().map(|(from, _)| *from).collect()
    }

    /// The calls that ask for the parts of `chain` from `heights`: each height with the commitment
    /// of the leaf of `chain` below it as the parent.
    fn calls_with_parents(
        chain: &[Leaf2<TestTypes>],
        heights: impl IntoIterator<Item = u64>,
    ) -> Vec<PartCall> {
        heights
            .into_iter()
            .map(|height| {
                let parent = Committable::commit(&leaves_at(chain, [height - 1])[0]);
                (height, parent)
            })
            .collect()
    }

    /// The leaves at `heights` of a valid chain on another fork than [`valid_chain`]: its first
    /// leaf certifies another parent, so none of its leaves names a leaf of `valid_chain` as its
    /// parent.
    fn other_fork(
        heights: std::ops::RangeInclusive<u64>,
        quorum1: &Quorum,
        quorum2: &Quorum,
        upgrade_lock: &UpgradeLock<TestTypes>,
    ) -> Vec<Leaf2<TestTypes>> {
        let (fork, _) = cert2_chain(
            heights,
            Commitment::from_raw([8; 32]),
            quorum1,
            quorum2,
            upgrade_lock,
        );
        fork
    }

    /// The commitments of `leaves`, in order.
    fn commits(leaves: &[Leaf2<TestTypes>]) -> Vec<Commitment<Leaf2<TestTypes>>> {
        leaves.iter().map(Committable::commit).collect()
    }

    type FetchedCert2 = anyhow::Result<Certificate2<TestTypes>>;

    /// A `fetch_cert2` that answers with `serve` and records each height it is asked for.
    fn recording_cert2<'a>(
        calls: &'a mut Vec<u64>,
        mut serve: impl FnMut(u64) -> FetchedCert2 + 'a,
    ) -> impl FnMut(u64) -> std::future::Ready<FetchedCert2> + 'a {
        move |height| {
            calls.push(height);
            std::future::ready(serve(height))
        }
    }

    /// A `fetch_cert2` that has no cert2 for any height and records each height it is asked for.
    fn no_cert2(calls: &mut Vec<u64>) -> impl FnMut(u64) -> std::future::Ready<FetchedCert2> + '_ {
        recording_cert2(calls, |height| Err(anyhow!("no cert2 for height {height}")))
    }

    /// A cert2 finalizing `leaf` at its view, for the epoch of its height, signed by `quorum`.
    fn finalizing_cert2(
        leaf: &Leaf2<TestTypes>,
        quorum: &Quorum,
        upgrade_lock: &UpgradeLock<TestTypes>,
    ) -> Certificate2<TestTypes> {
        signed_cert2(
            Vote2Data {
                leaf_commit: Committable::commit(leaf),
                epoch: EpochNumber::new(epoch_of(leaf.height())),
                block_number: leaf.height(),
            },
            *leaf.view_number(),
            quorum,
            upgrade_lock,
        )
    }

    /// A coordinator over a membership whose quorum is `quorum` in every epoch from 1 to
    /// `last_epoch`.
    fn one_quorum_coordinator(
        (_, peers): &Quorum,
        last_epoch: u64,
    ) -> EpochMembershipCoordinator<TestTypes> {
        let membership =
            StrictMembership::<TestTypes, StaticStakeTable<BLSPubKey, SchnorrPubKey>>::new(
                peers.clone(),
                peers.clone(),
                peers[0].stake_table_entry.stake_key,
                EPOCH_HEIGHT,
                EpochNumber::new(1),
            );
        // `new` gives the first epoch and the one after it a stake table.
        for epoch in 3..=last_epoch {
            membership.register_epoch(
                EpochNumber::new(epoch),
                hotshot_types::drb::INITIAL_DRB_RESULT,
            );
        }
        EpochMembershipCoordinator::new(
            membership,
            std::num::NonZeroU64::new(EPOCH_HEIGHT).unwrap(),
            &TestStorage::<TestTypes>::default(),
        )
    }

    /// A chain like [`valid_chain`], but with every QC and the cert2 signed by `quorum` in every
    /// epoch, so it can span any number of epochs.
    fn one_quorum_chain(
        heights: std::ops::RangeInclusive<u64>,
        quorum: &Quorum,
        upgrade_lock: &UpgradeLock<TestTypes>,
    ) -> (Vec<Leaf2<TestTypes>>, Certificate2<TestTypes>) {
        let mut parent = Commitment::from_raw([9; 32]);
        let mut chain = vec![];
        for height in heights {
            let parent_height = height - 1;
            let justify_qc = signed_qc(
                QuorumData2 {
                    leaf_commit: parent,
                    epoch: Some(EpochNumber::new(epoch_of(parent_height))),
                    block_number: Some(parent_height),
                },
                parent_height,
                quorum,
                upgrade_lock,
            );
            let leaf = make_leaf(
                height,
                height,
                epoch_of(height),
                justify_qc,
                NEW_PROTOCOL_VERSION,
            );
            parent = Committable::commit(&leaf);
            chain.push(leaf);
        }
        let cert2 = finalizing_cert2(chain.last().unwrap(), quorum, upgrade_lock);
        (chain, cert2)
    }

    fn upgrade_lock() -> UpgradeLock<TestTypes> {
        UpgradeLock::<TestTypes>::new(Upgrade::trivial(NEW_PROTOCOL_VERSION))
    }

    /// A first part with consecutive heights is the whole chain: it is verified as it is and no
    /// part is fetched. A single leaf is a whole chain too.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_whole_chain() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(2..=9, &quorum1, &quorum2, &upgrade_lock);

        let mut calls = vec![];
        let mut cert2_calls = vec![];
        let leaf = verify_new_protocol_leaf_chain_parts(
            chain.clone(),
            &coordinator,
            2,
            &upgrade_lock,
            cert2.clone(),
            recording(&mut calls, |from| {
                Err(anyhow!("asked for a part from {from}"))
            }),
            no_cert2(&mut cert2_calls),
        )
        .await
        .unwrap();
        assert_eq!(Committable::commit(&leaf), Committable::commit(&chain[0]));
        assert_eq!(calls, Vec::<u64>::new());

        let final_leaf = leaves_at(&chain, [9]);
        let leaf = verify_new_protocol_leaf_chain_parts(
            final_leaf.clone(),
            &coordinator,
            9,
            &upgrade_lock,
            cert2,
            recording(&mut calls, |from| {
                Err(anyhow!("asked for a part from {from}"))
            }),
            no_cert2(&mut cert2_calls),
        )
        .await
        .unwrap();
        assert_eq!(
            Committable::commit(&leaf),
            Committable::commit(&final_leaf[0])
        );
        assert_eq!(calls, Vec::<u64>::new());
    }

    /// A first part `[h, final]` is completed by asking for the chain from each missing height;
    /// here every part holds two leaves and the final leaf.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_two_leaves_per_part() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(2..=9, &quorum1, &quorum2, &upgrade_lock);

        let mut calls = vec![];
        let mut cert2_calls = vec![];
        let leaf = verify_new_protocol_leaf_chain_parts(
            leaves_at(&chain, [2, 9]),
            &coordinator,
            2,
            &upgrade_lock,
            cert2,
            recording(&mut calls, |from| Ok(cut_part(&chain, from, 2))),
            no_cert2(&mut cert2_calls),
        )
        .await
        .unwrap();
        assert_eq!(Committable::commit(&leaf), Committable::commit(&chain[0]));
        assert_eq!(calls, [3, 5, 7]);
    }

    /// A first part `[h, h + 1, final]` is completed one leaf per part.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_one_leaf_per_part() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(2..=9, &quorum1, &quorum2, &upgrade_lock);

        let mut calls = vec![];
        let mut cert2_calls = vec![];
        let leaf = verify_new_protocol_leaf_chain_parts(
            leaves_at(&chain, [2, 3, 9]),
            &coordinator,
            2,
            &upgrade_lock,
            cert2,
            recording(&mut calls, |from| Ok(cut_part(&chain, from, 1))),
            no_cert2(&mut cert2_calls),
        )
        .await
        .unwrap();
        assert_eq!(Committable::commit(&leaf), Committable::commit(&chain[0]));
        assert_eq!(calls, [4, 5, 6, 7, 8]);
    }

    /// Other responders may hold an earlier cert2, so their parts end at a lower finalizing leaf:
    /// a whole chain without the final leaf, or a cut chain ending with another leaf. The leaves
    /// that continue the chain are still used.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_end_at_lower_leaf() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(2..=9, &quorum1, &quorum2, &upgrade_lock);

        let mut calls = vec![];
        let mut cert2_calls = vec![];
        let leaf = verify_new_protocol_leaf_chain_parts(
            leaves_at(&chain, [2, 9]),
            &coordinator,
            2,
            &upgrade_lock,
            cert2,
            recording(&mut calls, |from| match from {
                // A whole chain up to a cert2 at 5.
                3 => Ok(leaves_at(&chain, [3, 4, 5])),
                // A cut chain up to a cert2 at 8.
                6 => Ok(leaves_at(&chain, [6, 8])),
                // A whole chain up to a cert2 at 8.
                7 => Ok(leaves_at(&chain, [7, 8])),
                _ => Err(anyhow!("unexpected request for the chain from {from}")),
            }),
            no_cert2(&mut cert2_calls),
        )
        .await
        .unwrap();
        assert_eq!(Committable::commit(&leaf), Committable::commit(&chain[0]));
        assert_eq!(calls, [3, 6, 7]);
    }

    /// For a cut chain, a cert2 that does not finalize the final leaf is rejected before any part
    /// is fetched: one for another leaf, and one signed by the wrong quorum.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_bad_cert2_fetches_nothing() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, _) = valid_chain(2..=9, &quorum1, &quorum2, &upgrade_lock);

        let leaf8 = &leaves_at(&chain, [8])[0];
        let other_leaf = signed_cert2(
            Vote2Data {
                leaf_commit: Committable::commit(leaf8),
                epoch: EpochNumber::new(1),
                block_number: 8,
            },
            8,
            &quorum1,
            &upgrade_lock,
        );
        let leaf9 = &leaves_at(&chain, [9])[0];
        let wrong_quorum = signed_cert2(
            Vote2Data {
                leaf_commit: Committable::commit(leaf9),
                epoch: EpochNumber::new(1),
                block_number: 9,
            },
            9,
            &quorum2,
            &upgrade_lock,
        );

        for cert2 in [other_leaf, wrong_quorum] {
            let mut calls = vec![];
            let mut cert2_calls = vec![];
            verify_new_protocol_leaf_chain_parts(
                leaves_at(&chain, [2, 9]),
                &coordinator,
                2,
                &upgrade_lock,
                cert2,
                recording(&mut calls, |from| Ok(cut_part(&chain, from, 2))),
                no_cert2(&mut cert2_calls),
            )
            .await
            .unwrap_err();
            assert_eq!(calls, Vec::<u64>::new());
        }
    }

    /// A part that does not start at the height asked for adds nothing, so it is an error.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_part_starts_elsewhere() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(2..=9, &quorum1, &quorum2, &upgrade_lock);

        let mut calls = vec![];
        let mut cert2_calls = vec![];
        verify_new_protocol_leaf_chain_parts(
            leaves_at(&chain, [2, 9]),
            &coordinator,
            2,
            &upgrade_lock,
            cert2,
            recording(&mut calls, |from| Ok(cut_part(&chain, from + 1, 2))),
            no_cert2(&mut cert2_calls),
        )
        .await
        .unwrap_err();
        assert_eq!(calls, [3]);
    }

    /// An empty part adds nothing, so it is an error.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_empty_part() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(2..=9, &quorum1, &quorum2, &upgrade_lock);

        let mut calls = vec![];
        let mut cert2_calls = vec![];
        verify_new_protocol_leaf_chain_parts(
            leaves_at(&chain, [2, 9]),
            &coordinator,
            2,
            &upgrade_lock,
            cert2,
            recording(&mut calls, |_| Ok(vec![])),
            no_cert2(&mut cert2_calls),
        )
        .await
        .unwrap_err();
        assert_eq!(calls, [3]);
    }

    /// A part with a validly signed leaf from another chain at the height asked for does not link
    /// to the leaves around it, so the assembled chain is rejected.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_forged_leaf() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(2..=9, &quorum1, &quorum2, &upgrade_lock);
        let (forged_chain, _) = cert2_chain(
            2..=9,
            Commitment::from_raw([8; 32]),
            &quorum1,
            &quorum2,
            &upgrade_lock,
        );
        let forged = &leaves_at(&forged_chain, [5])[0];
        assert_ne!(
            Committable::commit(forged),
            Committable::commit(&leaves_at(&chain, [5])[0])
        );

        let mut calls = vec![];
        let mut cert2_calls = vec![];
        verify_new_protocol_leaf_chain_parts(
            leaves_at(&chain, [2, 9]),
            &coordinator,
            2,
            &upgrade_lock,
            cert2,
            recording(&mut calls, |from| {
                let mut part = cut_part(&chain, from, 1);
                if from == 5 {
                    part[0] = forged.clone();
                }
                Ok(part)
            }),
            no_cert2(&mut cert2_calls),
        )
        .await
        .unwrap_err();
    }

    /// An error fetching a part is returned.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_fetch_error() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(2..=9, &quorum1, &quorum2, &upgrade_lock);

        let mut calls = vec![];
        let mut cert2_calls = vec![];
        let err = verify_new_protocol_leaf_chain_parts(
            leaves_at(&chain, [2, 9]),
            &coordinator,
            2,
            &upgrade_lock,
            cert2,
            recording(&mut calls, |_| Err(anyhow!("peer unavailable"))),
            no_cert2(&mut cert2_calls),
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("peer unavailable"), "{err:#}");
    }

    /// A cut chain whose parts cross from epoch 1 into epoch 2: each QC must claim the epoch of the
    /// block it certifies, and the cert2 is checked against epoch 2's quorum.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_across_epoch_boundary() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(7..=14, &quorum1, &quorum2, &upgrade_lock);

        let mut calls = vec![];
        let mut cert2_calls = vec![];
        let leaf = verify_new_protocol_leaf_chain_parts(
            leaves_at(&chain, [7, 14]),
            &coordinator,
            7,
            &upgrade_lock,
            cert2,
            recording(&mut calls, |from| Ok(cut_part(&chain, from, 2))),
            no_cert2(&mut cert2_calls),
        )
        .await
        .unwrap();
        assert_eq!(Committable::commit(&leaf), Committable::commit(&chain[0]));
        assert_eq!(calls, [8, 10, 12]);
    }

    /// A cut chain that is not complete after `MAX_LEAF_CHAIN_PARTS` parts is an error, and no
    /// more parts are fetched for it.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_stops_after_max_parts() {
        // One leaf per part needs 33 parts, from heights 3 to 35, to complete `[2, 36]`.
        const { assert!(MAX_LEAF_CHAIN_PARTS < 33) };
        let members = quorum(0..5);
        let upgrade_lock = upgrade_lock();
        let coordinator = one_quorum_coordinator(&members, epoch_of(36));
        let (chain, cert2) = one_quorum_chain(2..=36, &members, &upgrade_lock);
        // The chain itself is valid, so only the cap can make it fail.
        verify_new_protocol_leaf_chain(
            chain.clone(),
            &coordinator,
            2,
            &upgrade_lock,
            cert2.clone(),
        )
        .await
        .unwrap();

        let mut calls = vec![];
        let mut cert2_calls = vec![];
        let result = verify_new_protocol_leaf_chain_parts(
            leaves_at(&chain, [2, 36]),
            &coordinator,
            2,
            &upgrade_lock,
            cert2,
            recording(&mut calls, |from| Ok(cut_part(&chain, from, 1))),
            no_cert2(&mut cert2_calls),
        )
        .await;
        let expected: Vec<u64> = (3..=2 + MAX_LEAF_CHAIN_PARTS as u64).collect();
        assert_eq!(calls, expected);
        assert!(result.is_err(), "a chain needing 33 parts was accepted");
    }

    /// A whole part that ends below the final leaf, with a cert2 that finalizes its last leaf,
    /// completes the chain at once: no more parts are fetched. This holds for the first part
    /// fetched and for a later one, also when the nearer cert2 is in the next epoch.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_switches_to_a_nearer_final_leaf() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(2..=20, &quorum1, &quorum2, &upgrade_lock);

        let nearer = finalizing_cert2(&leaves_at(&chain, [5])[0], &quorum1, &upgrade_lock);
        let mut calls = vec![];
        let mut cert2_calls = vec![];
        let leaf = verify_new_protocol_leaf_chain_parts(
            leaves_at(&chain, [2, 20]),
            &coordinator,
            2,
            &upgrade_lock,
            cert2.clone(),
            recording(&mut calls, |from| match from {
                3 => Ok(leaves_at(&chain, [3, 4, 5])),
                _ => Ok(cut_part(&chain, from, 2)),
            }),
            recording_cert2(&mut cert2_calls, |height| match height {
                5 => Ok(nearer.clone()),
                _ => Err(anyhow!("no cert2 for height {height}")),
            }),
        )
        .await
        .unwrap();
        assert_eq!(Committable::commit(&leaf), Committable::commit(&chain[0]));
        assert_eq!(cert2_calls, [5]);
        assert_eq!(calls, [3]);

        // A cut part first, then a whole part up to a cert2 in epoch 2.
        let nearer = finalizing_cert2(&leaves_at(&chain, [12])[0], &quorum2, &upgrade_lock);
        let mut calls = vec![];
        let mut cert2_calls = vec![];
        let leaf = verify_new_protocol_leaf_chain_parts(
            leaves_at(&chain, [2, 20]),
            &coordinator,
            2,
            &upgrade_lock,
            cert2,
            recording(&mut calls, |from| match from {
                3 => Ok(cut_part(&chain, 3, 4)),
                7 => Ok(leaves_at(&chain, 7..=12)),
                _ => Ok(cut_part(&chain, from, 2)),
            }),
            recording_cert2(&mut cert2_calls, |height| match height {
                12 => Ok(nearer.clone()),
                _ => Err(anyhow!("no cert2 for height {height}")),
            }),
        )
        .await
        .unwrap();
        assert_eq!(Committable::commit(&leaf), Committable::commit(&chain[0]));
        assert_eq!(cert2_calls, [12]);
        assert_eq!(calls, [3, 7]);
    }

    /// When the cert2 for the last leaf of a whole part cannot be fetched, or does not finalize
    /// that leaf, the part's leaves are kept and the chain is completed up to the original final
    /// leaf.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_keeps_going_when_the_nearer_cert2_fails() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(2..=20, &quorum1, &quorum2, &upgrade_lock);
        let wrong_quorum = finalizing_cert2(&leaves_at(&chain, [5])[0], &quorum2, &upgrade_lock);

        for (case, nearer) in [
            ("no cert2", None),
            ("the cert2 for the final leaf", Some(cert2.clone())),
            ("a cert2 by the wrong quorum", Some(wrong_quorum)),
        ] {
            let mut calls = vec![];
            let mut cert2_calls = vec![];
            let leaf = verify_new_protocol_leaf_chain_parts(
                leaves_at(&chain, [2, 20]),
                &coordinator,
                2,
                &upgrade_lock,
                cert2.clone(),
                recording(&mut calls, |from| match from {
                    3 => Ok(leaves_at(&chain, [3, 4, 5])),
                    _ => Ok(cut_part(&chain, from, 2)),
                }),
                recording_cert2(&mut cert2_calls, |height| {
                    nearer
                        .clone()
                        .ok_or_else(|| anyhow!("no cert2 for height {height}"))
                }),
            )
            .await
            .unwrap_or_else(|err| panic!("{case}: {err:#}"));
            assert_eq!(
                Committable::commit(&leaf),
                Committable::commit(&chain[0]),
                "{case}"
            );
            assert_eq!(cert2_calls, [5], "{case}");
            assert_eq!(calls, [3, 6, 8, 10, 12, 14, 16, 18], "{case}");
        }
    }

    /// A first leaf that the parts do not link to is rejected: the whole part that names a nearer
    /// final leaf does not link to it, so the fetch fails before a cert2 is fetched for that leaf.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_nearer_final_leaf_checks_the_first_leaf() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(2..=20, &quorum1, &quorum2, &upgrade_lock);
        let (forged_chain, _) = cert2_chain(
            2..=2,
            Commitment::from_raw([8; 32]),
            &quorum1,
            &quorum2,
            &upgrade_lock,
        );
        let forged = forged_chain[0].clone();
        assert_ne!(Committable::commit(&forged), Committable::commit(&chain[0]));
        let nearer = finalizing_cert2(&leaves_at(&chain, [5])[0], &quorum1, &upgrade_lock);

        let mut calls = vec![];
        let mut cert2_calls = vec![];
        let result = verify_new_protocol_leaf_chain_parts(
            vec![forged, leaves_at(&chain, [20])[0].clone()],
            &coordinator,
            2,
            &upgrade_lock,
            cert2,
            recording(&mut calls, |from| match from {
                3 => Ok(leaves_at(&chain, [3, 4, 5])),
                _ => Ok(cut_part(&chain, from, 2)),
            }),
            recording_cert2(&mut cert2_calls, |height| match height {
                5 => Ok(nearer.clone()),
                _ => Err(anyhow!("no cert2 for height {height}")),
            }),
        )
        .await;
        assert!(
            result.is_err(),
            "a first leaf that does not link to the chain was accepted"
        );
        assert_eq!(cert2_calls, Vec::<u64>::new());
        assert_eq!(calls, [3]);
    }

    /// A nearer cert2 that does not finalize the part makes every try to finish at a nearer final
    /// leaf fail. A cert2 is fetched for at most `MAX_NEARER_CERT2_TRIES` whole parts; the later
    /// parts are still fetched and kept, and the chain completes at the final leaf.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_tries_a_nearer_final_leaf_at_most_max_times() {
        // Nine whole parts, from 3, 5, ..., 19, each end below the final leaf at 20.
        const { assert!(MAX_NEARER_CERT2_TRIES < 9) };
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(2..=20, &quorum1, &quorum2, &upgrade_lock);
        let fork = other_fork(2..=20, &quorum1, &quorum2, &upgrade_lock);
        let part_heights = |from: u64| from..=(from + 1).min(19);

        let mut calls = vec![];
        let mut cert2_calls = vec![];
        let result = verify_new_protocol_leaf_chain_parts(
            leaves_at(&chain, [2, 20]),
            &coordinator,
            2,
            &upgrade_lock,
            cert2,
            recording(&mut calls, |from| Ok(leaves_at(&chain, part_heights(from)))),
            recording_cert2(&mut cert2_calls, |height| {
                let leaf = &leaves_at(&fork, [height])[0];
                let signers = quorum_of(epoch_of(height), &quorum1, &quorum2);
                Ok(finalizing_cert2(leaf, signers, &upgrade_lock))
            }),
        )
        .await;
        let leaf = result.unwrap();
        assert_eq!(Committable::commit(&leaf), Committable::commit(&chain[0]));
        let part_starts: Vec<u64> = (3..20).step_by(2).collect();
        let tried: Vec<u64> = part_starts
            .iter()
            .take(MAX_NEARER_CERT2_TRIES)
            .map(|&from| *part_heights(from).end())
            .collect();
        assert_eq!(cert2_calls, tried);
        assert_eq!(calls, part_starts);
    }

    /// A part with a gap is not whole, so no cert2 is fetched for it, even when one exists. A part
    /// that ends at the final leaf needs no other cert2 either.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_no_switch_for_a_part_with_a_gap() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(2..=20, &quorum1, &quorum2, &upgrade_lock);

        let mut calls = vec![];
        let mut cert2_calls = vec![];
        let leaf = verify_new_protocol_leaf_chain_parts(
            leaves_at(&chain, [2, 20]),
            &coordinator,
            2,
            &upgrade_lock,
            cert2,
            recording(&mut calls, |from| match from {
                3 => Ok(leaves_at(&chain, [3, 4, 6])),
                _ => Ok(cut_part(&chain, from, 2)),
            }),
            recording_cert2(&mut cert2_calls, |height| {
                let leaf = &leaves_at(&chain, [height])[0];
                let signers = quorum_of(epoch_of(height), &quorum1, &quorum2);
                Ok(finalizing_cert2(leaf, signers, &upgrade_lock))
            }),
        )
        .await
        .unwrap();
        assert_eq!(Committable::commit(&leaf), Committable::commit(&chain[0]));
        assert_eq!(cert2_calls, Vec::<u64>::new());
        // The last part, `[19, 20]`, is whole and ends at the final leaf.
        assert_eq!(calls, [3, 5, 7, 9, 11, 13, 15, 17, 19]);
    }

    /// A cut chain may need more than 16 parts: one leaf per part completes `[2, 20]` in 17.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_completes_past_16_parts() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(2..=20, &quorum1, &quorum2, &upgrade_lock);

        let mut calls = vec![];
        let mut cert2_calls = vec![];
        let leaf = verify_new_protocol_leaf_chain_parts(
            leaves_at(&chain, [2, 20]),
            &coordinator,
            2,
            &upgrade_lock,
            cert2,
            recording(&mut calls, |from| Ok(cut_part(&chain, from, 1))),
            no_cert2(&mut cert2_calls),
        )
        .await
        .unwrap();
        assert_eq!(Committable::commit(&leaf), Committable::commit(&chain[0]));
        assert_eq!(calls, (3..=19).collect::<Vec<_>>());
        assert_eq!(cert2_calls, Vec::<u64>::new());
    }

    /// Each part is asked for with the commitment of the last leaf of the chain so far, the leaf
    /// just below the height asked for, as its parent.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_passes_the_parent() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(2..=9, &quorum1, &quorum2, &upgrade_lock);

        let mut calls = vec![];
        let mut cert2_calls = vec![];
        let leaf = verify_new_protocol_leaf_chain_parts(
            leaves_at(&chain, [2, 3, 9]),
            &coordinator,
            2,
            &upgrade_lock,
            cert2,
            recording_parents(&mut calls, |from| Ok(cut_part(&chain, from, 2))),
            no_cert2(&mut cert2_calls),
        )
        .await
        .unwrap();
        assert_eq!(Committable::commit(&leaf), Committable::commit(&chain[0]));
        assert_eq!(heights_of(&calls), [4, 6, 8]);
        assert_eq!(calls, calls_with_parents(&chain, [4, 6, 8]));
    }

    /// A part whose first leaf is at the height asked for, but from another fork, is an error at
    /// once: no later part is fetched.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_part_from_another_fork_fails_at_once() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(2..=9, &quorum1, &quorum2, &upgrade_lock);
        let fork = other_fork(2..=9, &quorum1, &quorum2, &upgrade_lock);

        let mut calls = vec![];
        let mut cert2_calls = vec![];
        let result = verify_new_protocol_leaf_chain_parts(
            leaves_at(&chain, [2, 9]),
            &coordinator,
            2,
            &upgrade_lock,
            cert2,
            recording(&mut calls, |from| match from {
                3 => Ok([leaves_at(&fork, [3, 4]), leaves_at(&chain, [9])].concat()),
                _ => Ok(cut_part(&chain, from, 2)),
            }),
            no_cert2(&mut cert2_calls),
        )
        .await;
        assert_eq!(calls, [3]);
        assert!(result.is_err(), "a part from another fork was accepted");
    }

    /// A whole part that ends below the final leaf but is from another fork is an error at once:
    /// no cert2 is fetched for its last leaf, even when one exists, and no later part is fetched.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_unlinked_whole_part_fetches_no_cert2() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(2..=20, &quorum1, &quorum2, &upgrade_lock);
        let fork = other_fork(2..=20, &quorum1, &quorum2, &upgrade_lock);

        let mut calls = vec![];
        let mut cert2_calls = vec![];
        let result = verify_new_protocol_leaf_chain_parts(
            leaves_at(&chain, [2, 20]),
            &coordinator,
            2,
            &upgrade_lock,
            cert2,
            recording(&mut calls, |from| match from {
                3 => Ok(leaves_at(&fork, [3, 4, 5])),
                _ => Ok(cut_part(&chain, from, 2)),
            }),
            recording_cert2(&mut cert2_calls, |height| {
                let leaf = &leaves_at(&fork, [height])[0];
                let signers = quorum_of(epoch_of(height), &quorum1, &quorum2);
                Ok(finalizing_cert2(leaf, signers, &upgrade_lock))
            }),
        )
        .await;
        assert_eq!(cert2_calls, Vec::<u64>::new());
        assert_eq!(calls, [3]);
        assert!(
            result.is_err(),
            "a whole part from another fork was accepted"
        );
    }

    /// A part whose first leaves link but a later leaf of its run is from another fork: only the
    /// linked leaves are kept, and the next part is asked from the height of that leaf, with the
    /// last kept leaf as its parent. Good parts then complete the chain.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_keeps_the_linked_leaves_of_a_part() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(2..=9, &quorum1, &quorum2, &upgrade_lock);
        let fork = other_fork(2..=9, &quorum1, &quorum2, &upgrade_lock);

        let mut calls = vec![];
        let mut cert2_calls = vec![];
        let result = verify_new_protocol_leaf_chain_parts(
            leaves_at(&chain, [2, 9]),
            &coordinator,
            2,
            &upgrade_lock,
            cert2,
            recording_parents(&mut calls, |from| match from {
                3 => Ok([
                    leaves_at(&chain, [3, 4]),
                    leaves_at(&fork, [5]),
                    leaves_at(&chain, [9]),
                ]
                .concat()),
                _ => Ok(cut_part(&chain, from, 2)),
            }),
            no_cert2(&mut cert2_calls),
        )
        .await;
        assert_eq!(heights_of(&calls), [3, 5, 7]);
        assert_eq!(calls, calls_with_parents(&chain, [3, 5, 7]));
        let leaf = result.unwrap();
        assert_eq!(Committable::commit(&leaf), Committable::commit(&chain[0]));
    }

    /// The first part of a cut chain is used only as far as its leaves link: from
    /// `[2, 3, 4', 5, final]`, with 4' from another fork, the first part is asked from 4 with the
    /// leaf at 3 as its parent, and good parts then complete the chain.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_cuts_the_first_part_at_a_broken_link() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let coordinator = coordinator(&quorum1, &quorum2);
        let (chain, cert2) = valid_chain(2..=9, &quorum1, &quorum2, &upgrade_lock);
        let fork = other_fork(2..=9, &quorum1, &quorum2, &upgrade_lock);
        let first_part = [
            leaves_at(&chain, [2, 3]),
            leaves_at(&fork, [4]),
            leaves_at(&chain, [5, 9]),
        ]
        .concat();

        let mut calls = vec![];
        let mut cert2_calls = vec![];
        let result = verify_new_protocol_leaf_chain_parts(
            first_part,
            &coordinator,
            2,
            &upgrade_lock,
            cert2,
            recording_parents(&mut calls, |from| Ok(cut_part(&chain, from, 2))),
            no_cert2(&mut cert2_calls),
        )
        .await;
        assert_eq!(heights_of(&calls), [4, 6, 8]);
        assert_eq!(calls, calls_with_parents(&chain, [4, 6, 8]));
        let leaf = result.unwrap();
        assert_eq!(Committable::commit(&leaf), Committable::commit(&chain[0]));
    }

    /// A linked cut part, `[next ..= e] ++ [final]`, is returned unchanged. Its final leaf, after
    /// the height gap, does not name the leaf before it, and that is not checked.
    #[test]
    fn test_leaf_chain_continuing_accepts_a_linked_cut_part() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let (chain, _) = valid_chain(2..=9, &quorum1, &quorum2, &upgrade_lock);
        let parent = Committable::commit(&leaves_at(&chain, [2])[0]);
        let part = leaves_at(&chain, [3, 4, 9]);
        assert_ne!(part[2].parent_commitment(), Committable::commit(&part[1]));

        let kept = leaf_chain_continuing(3, parent, part.clone()).unwrap();
        assert_eq!(commits(&kept), commits(&part));
    }

    /// A linked whole part, with consecutive heights from `next`, is returned unchanged.
    #[test]
    fn test_leaf_chain_continuing_accepts_a_linked_whole_part() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let (chain, _) = valid_chain(2..=9, &quorum1, &quorum2, &upgrade_lock);
        let parent = Committable::commit(&leaves_at(&chain, [2])[0]);
        let part = leaves_at(&chain, 3..=5);

        let kept = leaf_chain_continuing(3, parent, part.clone()).unwrap();
        assert_eq!(commits(&kept), commits(&part));
    }

    /// An empty part continues nothing, so it is rejected.
    #[test]
    fn test_leaf_chain_continuing_rejects_an_empty_part() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let (chain, _) = valid_chain(2..=9, &quorum1, &quorum2, &upgrade_lock);
        let parent = Committable::commit(&leaves_at(&chain, [2])[0]);

        let result = leaf_chain_continuing(3, parent, vec![]);
        assert!(result.is_err(), "an empty part was accepted");
    }

    /// A part whose first leaf is not at `next` is rejected, even when that leaf names `parent`.
    #[test]
    fn test_leaf_chain_continuing_rejects_a_part_at_another_height() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let (chain, _) = valid_chain(2..=9, &quorum1, &quorum2, &upgrade_lock);
        let parent = Committable::commit(&leaves_at(&chain, [3])[0]);
        let part = leaves_at(&chain, [4, 5, 9]);
        assert_eq!(part[0].parent_commitment(), parent);

        let result = leaf_chain_continuing(3, parent, part);
        assert!(result.is_err(), "a part from another height was accepted");
    }

    /// A part whose first leaf is at `next` but from another fork, so it does not name `parent`,
    /// is rejected.
    #[test]
    fn test_leaf_chain_continuing_rejects_a_first_leaf_from_another_fork() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let (chain, _) = valid_chain(2..=9, &quorum1, &quorum2, &upgrade_lock);
        let fork = other_fork(2..=9, &quorum1, &quorum2, &upgrade_lock);
        let parent = Committable::commit(&leaves_at(&chain, [2])[0]);
        let part = [leaves_at(&fork, [3, 4]), leaves_at(&chain, [9])].concat();

        let result = leaf_chain_continuing(3, parent, part);
        assert!(result.is_err(), "a part from another fork was accepted");
    }

    /// A part whose first leaves link, but whose consecutive run has a later leaf from another
    /// fork, is rejected.
    #[test]
    fn test_leaf_chain_continuing_rejects_a_later_leaf_from_another_fork() {
        let quorum1 = quorum(0..5);
        let quorum2 = quorum(5..10);
        let upgrade_lock = upgrade_lock();
        let (chain, _) = valid_chain(2..=9, &quorum1, &quorum2, &upgrade_lock);
        let fork = other_fork(2..=9, &quorum1, &quorum2, &upgrade_lock);
        let parent = Committable::commit(&leaves_at(&chain, [2])[0]);
        let part = [
            leaves_at(&chain, [3, 4]),
            leaves_at(&fork, [5]),
            leaves_at(&chain, [9]),
        ]
        .concat();

        let result = leaf_chain_continuing(3, parent, part);
        assert!(
            result.is_err(),
            "a part with a later leaf from another fork was accepted"
        );
    }

    /// A peer that dropped the signatures of its old certificates serves every leaf in digest form.
    /// The leaves from the root to the last block of an epoch then verify with the cert2 of that
    /// block, wherever in the leaves the certificates are.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_takes_stripped_leaves() {
        let quorum = quorum(0..5);
        let coordinator = coordinator(&quorum, &quorum);
        let (certificate, _) = slh_dsa_certificate_forms();
        for (place, edit) in certificates_beside_justify_qc(certificate.clone()) {
            let (full, stripped, cert2) = stripped_chain(&quorum, &certificate, &edit);
            let result = verify_new_protocol_leaf_chain(
                stripped.clone(),
                &coordinator,
                ROOT,
                &upgrade_lock(),
                cert2,
            )
            .await;
            let leaf = result.unwrap_or_else(|err| panic!("{place}: {err:#}"));
            assert_eq!(leaf, stripped[0], "{place}");
            assert_eq!(leaf.commit(), full[0].commit(), "{place}");
        }
    }

    /// The parts of a cut chain may hold stripped leaves as well.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_parts_takes_stripped_leaves() {
        let quorum = quorum(0..5);
        let coordinator = coordinator(&quorum, &quorum);
        let (certificate, _) = slh_dsa_certificate_forms();
        for (place, edit) in certificates_beside_justify_qc(certificate.clone()) {
            let (_, stripped, cert2) = stripped_chain(&quorum, &certificate, &edit);
            let mut calls = vec![];
            let mut cert2_calls = vec![];
            let result = verify_new_protocol_leaf_chain_parts(
                leaves_at(&stripped, [ROOT, LAST]),
                &coordinator,
                ROOT,
                &upgrade_lock(),
                cert2,
                recording(&mut calls, |from| Ok(cut_part(&stripped, from, 2))),
                no_cert2(&mut cert2_calls),
            )
            .await;
            let leaf = result.unwrap_or_else(|err| panic!("{place}: {err:#}"));
            assert_eq!(leaf, stripped[0], "{place}");
            assert_eq!(calls, [ROOT + 1, ROOT + 3], "{place}");
        }
    }

    /// The signatures of cert2 are the only ones checked, so it is rejected in digest form. That
    /// holds at the genesis view too, where a certificate passes its check whatever it holds.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_rejects_cert2_in_digest_form() {
        let (coordinator, leaf, cert2) = slh_dsa_finalized_leaf();
        let upgrade_lock = UpgradeLock::new(Upgrade::trivial(NEW_PROTOCOL_VERSION));
        let verify = |cert2| {
            let leaf = vec![leaf.clone()];
            verify_new_protocol_leaf_chain(leaf, &coordinator, LAST, &upgrade_lock, cert2)
        };
        assert_eq!(verify(cert2.clone()).await.unwrap(), leaf);

        let (mut digest, _) = cert2.strip_signatures();
        assert!(digest.has_digest_form());
        let err = verify(digest.clone()).await.unwrap_err();
        assert!(err.to_string().contains("in digest form"), "{err:#}");

        digest.view_number = ViewNumber::genesis();
        let err = verify(digest).await.unwrap_err();
        assert!(err.to_string().contains("genesis view"), "{err:#}");
    }

    /// A leaf names its parent by its parent commitment and in its justify QC. If either names
    /// another leaf the chain is rejected, even with a valid cert2 for its newest leaf.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_rejects_a_broken_link() {
        let quorum = quorum(0..5);
        let coordinator = coordinator(&quorum, &quorum);
        let upgrade_lock = upgrade_lock();
        let (chain, _) = valid_chain(ROOT..=LAST, &quorum, &quorum, &upgrade_lock);
        let (newest, ancestors) = chain.split_last().unwrap();
        for link in ["/parent_commitment", "/justify_qc/data/leaf_commit"] {
            let mut json = serde_json::to_value(newest).unwrap();
            let other = Commitment::<Leaf2<TestTypes>>::from_raw([8; 32]);
            *json.pointer_mut(link).unwrap() = serde_json::to_value(other).unwrap();
            let unlinked: Leaf2<TestTypes> = serde_json::from_value(json).unwrap();
            let cert2 = finalizing_cert2(&unlinked, &quorum, &upgrade_lock);

            let chain = [ancestors, &[unlinked]].concat();
            let result =
                verify_new_protocol_leaf_chain(chain, &coordinator, ROOT, &upgrade_lock, cert2)
                    .await;
            assert!(result.is_err(), "accepted with another leaf in {link}");
        }
    }

    /// A leaf from another fork, at the height and view of the leaf it replaces, is rejected at
    /// every height. So is a fork that replaces every leaf up to that height.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_verify_leaf_chain_rejects_a_swapped_leaf() {
        let quorum = quorum(0..5);
        let coordinator = coordinator(&quorum, &quorum);
        let upgrade_lock = upgrade_lock();
        let (chain, cert2) = valid_chain(ROOT..=LAST, &quorum, &quorum, &upgrade_lock);
        let fork = other_fork(ROOT..=LAST, &quorum, &quorum, &upgrade_lock);
        for i in 0..chain.len() {
            let one_leaf = [&chain[..i], &fork[i..=i], &chain[i + 1..]].concat();
            let up_to_leaf = [&fork[..=i], &chain[i + 1..]].concat();
            for swapped in [one_leaf, up_to_leaf] {
                let result = verify_new_protocol_leaf_chain(
                    swapped,
                    &coordinator,
                    ROOT,
                    &upgrade_lock,
                    cert2.clone(),
                )
                .await;
                assert!(result.is_err(), "accepted with a swapped leaf {i}");
            }
        }
    }

    /// The first epoch's root, and its last block.
    const ROOT: u64 = EPOCH_HEIGHT - 5;
    const LAST: u64 = EPOCH_HEIGHT;

    type EditProposal = Box<dyn Fn(&mut QuorumProposal2<TestTypes>)>;

    /// The leaves from [`ROOT`] to [`LAST`], with and without the signatures of their certificates,
    /// and a cert2 for the last one. Each leaf's justify QC has the signatures `certificate`, which
    /// do not sign it, and `edit` adds another certificate to its proposal.
    fn stripped_chain(
        quorum: &Quorum,
        certificate: &ConsensusQc,
        edit: &EditProposal,
    ) -> (
        Vec<Leaf2<TestTypes>>,
        Vec<Leaf2<TestTypes>>,
        Certificate2<TestTypes>,
    ) {
        let upgrade_lock = upgrade_lock();
        let mut parent = Commitment::from_raw([9; 32]);
        let mut full = vec![];
        let mut stripped = vec![];
        for height in ROOT..=LAST {
            let data = QuorumData2 {
                leaf_commit: parent,
                epoch: Some(EpochNumber::new(1)),
                block_number: Some(height - 1),
            };
            let mut justify_qc = signed_qc(data, height - 1, quorum, &upgrade_lock);
            justify_qc.signatures = Some(certificate.clone());
            let leaf = make_leaf_with(height, height, 1, justify_qc, NEW_PROTOCOL_VERSION, edit);
            parent = Committable::commit(&leaf);
            full.push(leaf.clone());

            let (leaf, _) = leaf.strip_signatures();
            assert!(leaf.justify_qc().has_digest_form());
            assert!(leaf.has_digest_form_beside_justify_qc());
            stripped.push(leaf);
        }
        let cert2 = finalizing_cert2(full.last().unwrap(), quorum, &upgrade_lock);
        (full, stripped, cert2)
    }

    /// The leaf at [`LAST`] and its cert2, signed by the SLH-DSA quorum of the coordinator.
    fn slh_dsa_finalized_leaf() -> (
        EpochMembershipCoordinator<TestTypesDualKey>,
        Leaf2<TestTypesDualKey>,
        Certificate2<TestTypesDualKey>,
    ) {
        let epoch = EpochNumber::new(1);
        let validators = [dual_key_validator([0; 32], 0, U256::ONE, true)];
        let coordinator = EpochMembershipCoordinator::new(
            switching_membership(&validators, &validators, EPOCH_HEIGHT, epoch, epoch),
            std::num::NonZeroU64::new(EPOCH_HEIGHT).unwrap(),
            &TestStorage::<TestTypesDualKey>::default(),
        );

        let parent = QuorumData2 {
            leaf_commit: Commitment::from_raw([9; 32]),
            epoch: Some(epoch),
            block_number: Some(LAST - 1),
        };
        let view = ViewNumber::new(LAST - 1);
        let justify_qc = SimpleCertificate::new(parent, parent.commit(), view, None, PhantomData);
        let leaf = make_leaf_with(LAST, LAST, 1, justify_qc, NEW_PROTOCOL_VERSION, |_| ());

        let data = Vote2Data {
            leaf_commit: leaf.commit(),
            epoch,
            block_number: LAST,
        };
        let view = ViewNumber::new(LAST);
        let upgrade_lock = UpgradeLock::new(Upgrade::trivial(NEW_PROTOCOL_VERSION));
        let commit = VersionedVoteData::new_infallible(data.clone(), view, &upgrade_lock).commit();
        let key = &validators[0].private_key;
        let signature = ConsensusPubKey::sign(key, commit.as_ref(), SchemeId::SlhDsa).unwrap();
        let table = coordinator.stake_table_for_epoch(epoch).unwrap();
        let entries = StakeTableEntries::<TestTypesDualKey>::from_iter(table.stake_table()).0;
        let params = ConsensusPubKey::public_parameter(&entries, table.success_threshold());
        let signatures = BTreeMap::from([(0, signature)]);
        let certificate = ConsensusPubKey::assemble(&params, &signatures).unwrap();
        let cert2 = Certificate2::create_signed_certificate(commit, data, certificate, view);
        (coordinator, leaf, cert2)
    }

    /// Puts `qc` into each place of a leaf that holds a certificate, but for its justify QC.
    fn certificates_beside_justify_qc(qc: ConsensusQc) -> Vec<(&'static str, EditProposal)> {
        let view = ViewNumber::new(1);
        let epoch = EpochNumber::new(1);
        let quorum_data = QuorumData2 {
            leaf_commit: Commitment::from_raw([7; 32]),
            epoch: Some(epoch),
            block_number: Some(1),
        };
        let next_epoch_qc = certificate(NextEpochQuorumData2::from(quorum_data), &qc);
        let upgrade = certificate(
            UpgradeProposalData {
                old_version: NEW_PROTOCOL_VERSION,
                new_version: versions::SLH_DSA_VERSION,
                decide_by: view,
                new_version_hash: vec![],
                old_version_last_view: view,
                new_version_first_view: view,
            },
            &qc,
        );
        let timeout = certificate(
            TimeoutData2 {
                view,
                epoch: Some(epoch),
            },
            &qc,
        );
        let view_sync = certificate(
            ViewSyncFinalizeData2 {
                relay: 0,
                round: view,
                epoch: Some(epoch),
            },
            &qc,
        );
        let bls = sign(&quorum(0..5), b"not checked");
        let timeout3 = |lock_cert, latest: &ConsensusQc, earlier: &ConsensusQc| {
            ViewChangeEvidence2::Timeout3(TimeoutCertificate3 {
                view_number: view,
                epoch,
                latest: LatestTimeoutSignatures {
                    lock_cert,
                    signatures: latest.clone(),
                },
                earlier: vec![TimeoutSignatures {
                    lock: None,
                    signatures: earlier.clone(),
                }],
            })
        };
        let evidence = |evidence: ViewChangeEvidence2<TestTypes>| -> EditProposal {
            Box::new(move |proposal| proposal.view_change_evidence = Some(evidence.clone()))
        };
        vec![
            (
                "next_epoch_justify_qc",
                Box::new(move |proposal| {
                    proposal.next_epoch_justify_qc = Some(next_epoch_qc.clone())
                }),
            ),
            (
                "upgrade_certificate",
                Box::new(move |proposal| proposal.upgrade_certificate = Some(upgrade.clone())),
            ),
            (
                "timeout certificate",
                evidence(ViewChangeEvidence2::Timeout(timeout)),
            ),
            (
                "view sync certificate",
                evidence(ViewChangeEvidence2::ViewSync(view_sync)),
            ),
            (
                "latest timeout signatures",
                evidence(timeout3(None, &qc, &bls)),
            ),
            (
                "earlier timeout signatures",
                evidence(timeout3(None, &bls, &qc)),
            ),
            (
                "lock certificate",
                evidence(timeout3(Some(certificate(quorum_data, &qc)), &bls, &bls)),
            ),
        ]
    }

    /// A certificate of `data` with the signatures `qc`, which do not sign it.
    fn certificate<V: Voteable<TestTypes> + 'static, S: Threshold<TestTypes>>(
        data: V,
        qc: &ConsensusQc,
    ) -> SimpleCertificate<TestTypes, V, S> {
        let commitment = data.commit();
        SimpleCertificate::new(
            data,
            commitment,
            ViewNumber::new(1),
            Some(qc.clone()),
            PhantomData,
        )
    }
}
