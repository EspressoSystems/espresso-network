use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use committable::Committable;
use espresso_types::{Certificate2, Leaf2, SeqTypes};
use hotshot_query_service_types::availability::LeafQueryData;
use hotshot_types::{
    data::EpochNumber,
    epoch_membership::EpochMembership,
    simple_certificate::QuorumCertificate2,
    traits::block_contents::BlockHeader,
    utils::{epoch_from_block_number, is_last_block},
    vote::HasViewNumber,
};
use serde::{Deserialize, Serialize};
use versions::{EPOCH_VERSION, NEW_PROTOCOL_VERSION};

use super::{
    header::HeaderProof,
    quorum::{Certificate, ChainVersions, Quorum},
};
use crate::consensus::quorum::StakeTableQuorum;

/// Data sufficient to convince a client that a certain leaf is finalized.
///
/// There are different types of proofs for different scenarios and protocol versions. New proof
/// types can be added while remaining compatible with old serialized proofs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub enum FinalityProof {
    /// The client has stated that they already trust the finality of this particular leaf.
    #[default]
    Assumption,

    /// The finality follows from a 2-chain of QCs using the HotStuff2 commit rule.
    ///
    /// The requirements for checking finality of a leaf given a 2-chain of QCs are:
    /// * The leaf has a protocol version indicating it was created via HotStuff2
    /// * `committing_qc.leaf_commit() == leaf.commit()`
    /// * `committing_qc.view_number() == leaf.view_number()`
    /// * `deciding_qc.view_number() == committing_qc.view_number() + 1`
    /// * `deciding_qc` signs `deciding_leaf`, whose parent is the leaf. Consecutive views do not
    ///   imply this: after a timeout a leader builds on the parent of the previous view's leaf,
    ///   and that sibling's QC is from the view right after the leaf's QC.
    /// * Both QCs have a valid threshold signature given a stake table. When the leaf is the last
    ///   leaf of an epoch, the deciding QC is produced in the subsequent epoch and is checked
    ///   against the next epoch's stake table.
    HotStuff2 {
        committing_qc: Arc<Certificate>,
        deciding_qc: Arc<Certificate>,
        deciding_leaf: Box<Leaf2>,
    },

    /// The finality follows from a Certificate2 in the new protocol.
    ///
    /// Certificate2 proves finality. The QC is needed to reconstruct the returned
    /// [`LeafQueryData`] when the proof contains only the leaf committed by cert2.
    NewProtocol {
        cert2: Arc<Certificate2<SeqTypes>>,
        leaf_qc: Box<QuorumCertificate2<SeqTypes>>,
    },

    /// The finality follows from a 3-chain of QCs using the original HotStuff commit rule.
    ///
    /// The requirements for checking finality of a leaf via the 3-chain rule are similar to the
    /// `HotStuff2` finality rule, but an extra QC is required with a consecutive view number.
    /// `committing_qc` signs `committing_leaf`, whose parent is the leaf, and `deciding_qc` signs
    /// `deciding_leaf`, whose parent is `committing_leaf`.
    HotStuff {
        precommit_qc: Arc<Certificate>,
        committing_qc: Arc<Certificate>,
        deciding_qc: Arc<Certificate>,
        committing_leaf: Box<Leaf2>,
        deciding_leaf: Box<Leaf2>,
    },

    /// The leaf is on the chain below a finalized leaf, the anchor, by hashes alone.
    ///
    /// From 0.8 on, a header commits to its parent leaf. So the block Merkle tree, which commits to
    /// every header, commits to every leaf whose child has such a header.
    ///
    /// The requirements for checking finality of a leaf this way are:
    /// * The header at the next height commits to a parent leaf, and `leaf.commit()` is that
    ///   commitment
    /// * `child` proves that header under the anchor's block Merkle root, which covers it only if
    ///   the anchor is at least 2 above the leaf
    /// * The anchor is finalized. If it comes with the proof, it is in the leaf's own epoch, so that
    ///   the proof rests on the keys of that epoch, as one by signatures does, and not on those of
    ///   any later epoch the prover picks
    ///
    /// This checks no signature on the leaf or in it, so any certificate there may be in digest
    /// form.
    Inclusion {
        /// The header after the leaf's, with its path in the anchor's block Merkle tree.
        child: Box<HeaderProof>,
        /// A QC naming the leaf, needed to rebuild the leaf's query data. It is not verified.
        leaf_qc: Box<QuorumCertificate2<SeqTypes>>,
        /// [`None`] if the client has stated that it already trusts the anchor. Otherwise a leaf of
        /// the proven leaf's epoch, usually the last one.
        anchor: Option<Box<CommittedLeaf>>,
    },
}

/// A new-protocol leaf with the certificate that commits it directly.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct CommittedLeaf {
    pub leaf: Leaf2,
    pub cert2: Certificate2<SeqTypes>,
}

/// A hint that allows a verifier to verify a proof.
///
/// The hint should be supplied by the verifier (e.g. the light client). It represents the root of
/// trust for this proof.
#[derive(Clone, Copy, Debug)]
pub enum LeafProofHint<'a, Q> {
    /// The root of trust is a quorum for a particular epoch.
    ///
    /// This quorum can be used to verify the [`Certificate`]s that make up a
    /// [`HotStuff`](FinalityProof::HotStuff) or [`HotStuff2`](FinalityProof::HotStuff2)
    /// [`FinalityProof`].
    Quorum(&'a Q),

    /// The root of trust is an existing leaf that is already known by the verifier to be finalized.
    ///
    /// This can be used to check that the leaf chain in a [`LeafProof`] leads up to a leaf that is
    /// finalized, and thus the whole chain is finalized. It can also be the anchor of an
    /// [`Inclusion`](FinalityProof::Inclusion) proof.
    Assumption(&'a Leaf2),
}

impl<'a> LeafProofHint<'a, StakeTableQuorum<EpochMembership<SeqTypes>>> {
    /// Construct a [`LeafProofHint`] from a known-finalized leaf, where the quorum type doesn't
    /// matter.
    ///
    /// If the quorum type matters (even though it will not be used in verification whenever the
    /// known-finalized leaf is used), use `LeafProofHint::<Q>::Assumption(leaf)` to specify the
    /// quorum type `Q` explicitly.
    pub fn assumption(leaf: &'a Leaf2) -> Self {
        Self::Assumption(leaf)
    }
}

/// A proof that a leaf is finalized.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct LeafProof {
    /// A chain of leaves from the requested leaf to a provably finalized leaf.
    ///
    /// The chain is in chronological order, so `leaves[0]` is the requested leaf and
    /// `leaves.last()` is a leaf which is known or can be proven to be finalized. The chain is
    /// joined by `parent_commitment`, so it can be validated by recomputing the commitment of each
    /// leaf and comparing to the parent commitment of the next.
    leaves: Vec<Leaf2>,

    /// Some extra data proving finality for the last leaf in `leaves`.
    proof: FinalityProof,
}

impl LeafProof {
    /// Verify the proof.
    ///
    /// If successful, returns the leaf which is proven finalized. The QC returned with it names the
    /// leaf, but its signatures are not verified, and it may be in digest form.
    pub async fn verify(
        &self,
        hint: LeafProofHint<'_, impl Quorum>,
    ) -> Result<LeafQueryData<SeqTypes>> {
        let mut leaves = self.leaves.iter();
        let leaf = leaves.next().context("empty leaf chain")?;

        // The QC signing `leaf`. This either comes from the next leaf in the chain, or from the
        // final QC chain in case the leaf chain contains only this single leaf.
        let mut opt_qc = None;

        // Verify chaining by recomputing hashes.
        let mut curr = leaf;
        for next in leaves {
            ensure!(curr.commit() == next.parent_commitment());
            ensure!(
                curr.height().checked_add(1) == Some(next.height())
                    && next.view_number() > curr.view_number(),
                "leaf {} at view {} does not extend leaf {} at view {}",
                next.height(),
                next.view_number(),
                curr.height(),
                curr.view_number()
            );
            curr = next;

            if opt_qc.is_none() {
                // Get the QC signing `leaf` from the justify QC of the subsequent leaf.
                opt_qc = Some(next.justify_qc().clone());
            }
        }

        // Check that the final leaf is actually finalized and get the QC which signs it.
        let final_qc = match (&self.proof, hint) {
            (FinalityProof::Assumption, LeafProofHint::Assumption(finalized)) => {
                // The prover claims that we already have a finalized leaf whose parent is the
                // current leaf.
                ensure!(finalized.parent_commitment() == curr.commit());
                finalized.justify_qc().clone()
            },
            (
                FinalityProof::HotStuff2 {
                    committing_qc,
                    deciding_qc,
                    deciding_leaf,
                },
                LeafProofHint::Quorum(quorum),
            ) => {
                ensure_signs_child(deciding_qc, deciding_leaf, curr)?;

                // Check that the given QCs form a 2-chain, which proves `curr` finalized under
                // HotStuff2.
                let ChainVersions {
                    leaf: version,
                    max_cert,
                } = quorum
                    .verify_qc_chain_and_get_version(curr, [&**committing_qc, &**deciding_qc])
                    .await?;

                // Check that HotStuff2 is the appropriate commit rule to use. HotStuff2 commit
                // rule was introduced with the epochs version of HotShot and retired by the new
                // protocol.
                ensure!(version >= EPOCH_VERSION);
                ensure!(
                    version < NEW_PROTOCOL_VERSION,
                    "HotStuff2 finality proof used for new-protocol leaf"
                );
                // The 2-chain rule is only sound if every QC in the chain predates the cutover;
                // post-cutover QCs do not imply finality.
                ensure!(
                    max_cert < NEW_PROTOCOL_VERSION,
                    "HotStuff2 finality proof spans the new-protocol cutover"
                );

                committing_qc.qc().clone()
            },
            (
                FinalityProof::HotStuff {
                    precommit_qc,
                    committing_qc,
                    deciding_qc,
                    committing_leaf,
                    deciding_leaf,
                },
                LeafProofHint::Quorum(quorum),
            ) => {
                ensure_signs_child(committing_qc, committing_leaf, curr)?;
                ensure_signs_child(deciding_qc, deciding_leaf, committing_leaf)?;

                // Check that the given QCs form a 3-chain, which proves `curr` finalized under
                // HotStuff.
                let ChainVersions { leaf: version, .. } = quorum
                    .verify_qc_chain_and_get_version(
                        curr,
                        [&**precommit_qc, &**committing_qc, &**deciding_qc],
                    )
                    .await?;

                // Check that HotStuff is the appropriate commit rule to use. HotStuff commit rule
                // was deprecated with the epochs version of HotShot.
                ensure!(version < EPOCH_VERSION);

                precommit_qc.qc().clone()
            },
            (FinalityProof::NewProtocol { cert2, leaf_qc }, LeafProofHint::Quorum(quorum)) => {
                verify_direct_commit(cert2, curr, quorum).await?;
                leaf_qc.as_ref().clone()
            },
            (
                FinalityProof::Inclusion {
                    child,
                    leaf_qc,
                    anchor: None,
                },
                LeafProofHint::Assumption(finalized),
            ) => {
                verify_inclusion(curr, child, finalized)?;
                leaf_qc.as_ref().clone()
            },
            (
                FinalityProof::Inclusion {
                    child,
                    leaf_qc,
                    anchor: Some(anchor),
                },
                LeafProofHint::Quorum(quorum),
            ) => {
                verify_inclusion(curr, child, &anchor.leaf)?;
                ensure_same_epoch(leaf, &anchor.leaf, quorum.epoch_height())?;
                verify_direct_commit(&anchor.cert2, &anchor.leaf, quorum)
                    .await
                    .context("verifying the anchor")?;
                leaf_qc.as_ref().clone()
            },
            (proof, hint) => {
                let required = match proof {
                    FinalityProof::Assumption | FinalityProof::Inclusion { anchor: None, .. } => {
                        "finalized leaf"
                    },
                    FinalityProof::HotStuff { .. }
                    | FinalityProof::HotStuff2 { .. }
                    | FinalityProof::NewProtocol { .. }
                    | FinalityProof::Inclusion {
                        anchor: Some(_), ..
                    } => "quorum",
                };
                let supplied = match hint {
                    LeafProofHint::Assumption(..) => "finalized leaf",
                    LeafProofHint::Quorum(..) => "quorum",
                };
                bail!(
                    "verifier supplied wrong hint for proof: proof requires a {required} but \
                     supplied hint is {supplied}"
                );
            },
        };

        // Take the QC which signs the requested leaf: either the one we saved earlier, or the one
        // signing the latest leaf in case the latest leaf is also the requested leaf.
        let qc = opt_qc.unwrap_or(final_qc);

        let info = LeafQueryData::new(leaf.clone(), qc)?;
        Ok(info)
    }

    /// Append a new leaf to the proof's chain.
    ///
    /// Returns `true` if and only if we have enough data to prove at least the first leaf in the
    /// chain finalized.
    pub fn push(&mut self, new_leaf: LeafQueryData<SeqTypes>) -> bool {
        let len = self.leaves.len();

        // Check if the new leaf plus the last saved leaf contain justifying QCs that form a
        // HotStuff2 QC chain for the leaf before. The deciding QC signs `leaves[len - 1]`, so
        // bounding that leaf's version keeps the whole chain pre-cutover.
        if len >= 2
            && self.leaves[len - 2].block_header().version() >= EPOCH_VERSION
            && self.leaves[len - 1].block_header().version() < NEW_PROTOCOL_VERSION
        {
            let committing_qc = Certificate::for_parent(&self.leaves[len - 1]);
            let deciding_qc = Certificate::for_parent(new_leaf.leaf());
            if committing_qc.view_number() == self.leaves[len - 2].view_number()
                && deciding_qc.view_number() == committing_qc.view_number() + 1
            {
                // Sanity check: the leaves are a chain, so each one's justify QC signs the leaf
                // before it.
                debug_assert!(committing_qc.leaf_commit() == self.leaves[len - 2].commit());
                debug_assert!(deciding_qc.leaf_commit() == self.leaves[len - 1].commit());

                // The last leaf is not one this chain proves. It leaves the chain and goes into the
                // proof as the leaf the deciding QC signs.
                let deciding_leaf = Box::new(self.leaves.remove(len - 1));
                self.proof = FinalityProof::HotStuff2 {
                    committing_qc: Arc::new(committing_qc),
                    deciding_qc: Arc::new(deciding_qc),
                    deciding_leaf,
                };

                return true;
            }
        }

        // Check if the new leaf plus the last saved leaf contain QCs that form a legacy HotStuff
        // QC chain for the leaf before.
        if len >= 3 && self.leaves[len - 3].block_header().version() < EPOCH_VERSION {
            let precommit_qc = Certificate::for_parent(&self.leaves[len - 2]);
            let committing_qc = Certificate::for_parent(&self.leaves[len - 1]);
            let deciding_qc = Certificate::for_parent(new_leaf.leaf());
            if precommit_qc.view_number() == self.leaves[len - 3].view_number()
                && committing_qc.view_number() == precommit_qc.view_number() + 1
                && deciding_qc.view_number() == committing_qc.view_number() + 1
            {
                // Sanity check: the leaves are a chain, so each one's justify QC signs the leaf
                // before it.
                debug_assert!(precommit_qc.leaf_commit() == self.leaves[len - 3].commit());
                debug_assert!(committing_qc.leaf_commit() == self.leaves[len - 2].commit());
                debug_assert!(deciding_qc.leaf_commit() == self.leaves[len - 1].commit());

                // As for HotStuff2, the last two leaves are the ones the later QCs sign.
                let deciding_leaf = Box::new(self.leaves.remove(len - 1));
                let committing_leaf = Box::new(self.leaves.remove(len - 2));
                self.proof = FinalityProof::HotStuff {
                    precommit_qc: Arc::new(precommit_qc),
                    committing_qc: Arc::new(committing_qc),
                    deciding_qc: Arc::new(deciding_qc),
                    committing_leaf,
                    deciding_leaf,
                };

                return true;
            }
        }

        // Nothing is finalized yet, just save the new leaf.
        self.leaves.push(new_leaf.leaf().clone());
        false
    }

    /// Complete a finality proof using the new protocol Certificate2.
    pub fn add_certificate(
        &mut self,
        cert2: Arc<Certificate2<SeqTypes>>,
        leaf_qc: QuorumCertificate2<SeqTypes>,
    ) {
        debug_assert!(cert2.data.leaf_commit == self.leaves[self.leaves.len() - 1].commit());

        self.proof = FinalityProof::NewProtocol {
            cert2,
            leaf_qc: Box::new(leaf_qc),
        };
    }

    /// Complete a finality proof using the header after the last leaf, proven under the block
    /// Merkle root of `anchor`, or of a leaf the client already trusts if `anchor` is [`None`].
    pub fn add_inclusion(
        &mut self,
        child: HeaderProof,
        leaf_qc: QuorumCertificate2<SeqTypes>,
        anchor: Option<CommittedLeaf>,
    ) {
        self.proof = FinalityProof::Inclusion {
            child: Box::new(child),
            leaf_qc: Box::new(leaf_qc),
            anchor: anchor.map(Box::new),
        };
    }

    /// Inspect the raw finality proof within the larger proof.
    pub fn proof(&self) -> &FinalityProof {
        &self.proof
    }

    /// Inspect the leaf chain, requested leaf first, without verifying it.
    pub fn leaves(&self) -> &[Leaf2] {
        &self.leaves
    }

    /// The epoch number whose quorum is needed to verify this proof.
    ///
    /// This determines the kind of [`LeafProofHint`] needed to verify the proof. If [`Some`], then
    /// a [`LeafProofHint::Quorum`] is needed with a quorum from this epoch. If [`None`], then a
    /// [`LeafProofHint::Assumption`] is needed.
    pub fn epoch(&self, epoch_height: u64) -> Result<Option<EpochNumber>> {
        let signed_leaf = match &self.proof {
            FinalityProof::Assumption | FinalityProof::Inclusion { anchor: None, .. } => {
                return Ok(None);
            },
            FinalityProof::Inclusion {
                anchor: Some(anchor),
                ..
            } => &anchor.leaf,
            FinalityProof::HotStuff { .. }
            | FinalityProof::HotStuff2 { .. }
            | FinalityProof::NewProtocol { .. } => {
                self.leaves.last().context("empty leaf chain")?
            },
        };
        let epoch = epoch_from_block_number(signed_leaf.height(), epoch_height);
        Ok(Some(epoch.into()))
    }
}

/// Check that `cert2` commits `leaf` directly, with signatures from `quorum`.
async fn verify_direct_commit(
    cert2: &Certificate2<SeqTypes>,
    leaf: &Leaf2,
    quorum: &impl Quorum,
) -> Result<()> {
    let version = leaf.block_header().version();
    ensure!(
        version >= NEW_PROTOCOL_VERSION,
        "new protocol finality proof used for pre-new-protocol leaf"
    );
    ensure!(
        cert2.data.leaf_commit == leaf.commit(),
        "cert2 leaf commitment does not match leaf"
    );
    // A re-vote commits the last block of an epoch again, at a view of its own, so the commit may
    // be later than the leaf. No other block is voted on again. These are the node's checks in
    // `verify_new_protocol_leaf_chain`.
    ensure!(
        cert2.view_number() >= leaf.view_number(),
        "cert2 view number is earlier than the leaf"
    );
    ensure!(
        cert2.data.block_number == leaf.block_header().block_number(),
        "cert2 block number does not match leaf"
    );
    if cert2.view_number() > leaf.view_number() {
        ensure!(
            is_last_block(leaf.height(), quorum.epoch_height()),
            "cert2 view is after the leaf's, which is not the last block of its epoch"
        );
    }
    let epoch = EpochNumber::new(epoch_from_block_number(
        leaf.height(),
        quorum.epoch_height(),
    ));
    ensure!(
        cert2.data.epoch == epoch,
        "cert2 epoch {} does not match the leaf's epoch {epoch}",
        cert2.data.epoch
    );

    quorum
        .verify_cert2(cert2, version)
        .await
        .context("verifying cert2 signature")
}

/// Check that `child` is the header after `leaf`, that it commits to `leaf`, and that it is on the
/// chain below `anchor`.
fn verify_inclusion(leaf: &Leaf2, child: &HeaderProof, anchor: &Leaf2) -> Result<()> {
    let child_height = child.header().height();
    ensure!(
        leaf.height().checked_add(1) == Some(child_height),
        "inclusion proof for leaf {} has the header at height {child_height}",
        leaf.height()
    );
    // A block Merkle root covers only the headers below its own.
    ensure!(
        anchor.height() > child_height,
        "anchor at height {} is too low to prove the header at height {child_height}",
        anchor.height()
    );
    let header = child
        .verify_ref(anchor.block_header().block_merkle_tree_root())
        .context("verifying the header after the leaf")?;
    // The version is part of the header's commitment, so a prover cannot hide the field.
    let parent_leaf = header.parent_leaf_commitment().with_context(|| {
        format!(
            "header at height {child_height} has version {}, which does not commit to its parent \
             leaf",
            header.version()
        )
    })?;
    ensure!(
        parent_leaf == leaf.commit(),
        "header at height {child_height} commits to parent leaf {parent_leaf}, not to {}",
        leaf.commit()
    );
    Ok(())
}

fn ensure_same_epoch(leaf: &Leaf2, anchor: &Leaf2, epoch_height: u64) -> Result<()> {
    let epoch = epoch_from_block_number(leaf.height(), epoch_height);
    let anchor_epoch = epoch_from_block_number(anchor.height(), epoch_height);
    ensure!(
        epoch == anchor_epoch,
        "anchor at height {} is in epoch {anchor_epoch}, but leaf {} is in epoch {epoch}",
        anchor.height(),
        leaf.height()
    );
    Ok(())
}

fn ensure_signs_child(qc: &Certificate, child: &Leaf2, parent: &Leaf2) -> Result<()> {
    ensure!(
        qc.leaf_commit() == child.commit(),
        "QC from view {} does not sign leaf {} at view {}",
        qc.view_number(),
        child.height(),
        child.view_number()
    );
    ensure!(
        qc.view_number() == child.view_number(),
        "QC from view {} signs leaf {} from view {}",
        qc.view_number(),
        child.height(),
        child.view_number()
    );
    ensure!(
        child.parent_commitment() == parent.commit()
            && parent.height().checked_add(1) == Some(child.height()),
        "leaf {} at view {} does not extend leaf {} at view {}",
        child.height(),
        child.view_number(),
        parent.height(),
        parent.view_number()
    );
    Ok(())
}

#[cfg(test)]
mod test {
    use std::marker::PhantomData;

    use espresso_types::BLOCK_MERKLE_TREE_HEIGHT;
    use hotshot_types::{
        data::{ViewNumber, digest_form::HasDigestForm, strip::StripSignatures},
        simple_vote::Vote2Data,
    };
    use jf_merkle_tree_compat::{
        AppendableMerkleTreeScheme, MerkleTreeScheme, prelude::SHA3MerkleTree,
    };
    use pretty_assertions::assert_eq;
    use vbs::{BinarySerializer, Serializer, version::StaticVersion};
    use versions::{
        DRB_AND_HEADER_UPGRADE_VERSION, SLH_DSA_VERSION, TIMEOUT_EPOCH_VERSION, Upgrade,
    };

    use super::*;
    use crate::testing::{
        AlwaysFalseQuorum, AlwaysTrueQuorum, LEAF_CHAIN_EPOCH_HEIGHT, LEGACY_VERSION,
        VersionCheckQuorum, custom_leaf_chain, leaf_chain, leaf_chain_with_upgrade,
        slh_dsa_signatures,
    };

    /// A new-protocol proof for `leaf` alone, by a `Certificate2` at `view` naming `epoch`.
    fn cert2_proof(leaf: &LeafQueryData<SeqTypes>, view: u64, epoch: u64) -> LeafProof {
        LeafProof {
            leaves: vec![leaf.leaf().clone()],
            proof: FinalityProof::NewProtocol {
                cert2: Arc::new(unsigned_cert2(leaf, view, epoch)),
                leaf_qc: Box::new(leaf.qc().clone()),
            },
        }
    }

    /// A `Certificate2` for `leaf`, for the quorums here that accept any signature.
    fn unsigned_cert2(
        leaf: &LeafQueryData<SeqTypes>,
        view: u64,
        epoch: u64,
    ) -> Certificate2<SeqTypes> {
        let data = Vote2Data {
            leaf_commit: leaf.leaf().commit(),
            epoch: EpochNumber::new(epoch),
            block_number: leaf.leaf().height(),
        };
        let commitment = data.commit();
        Certificate2::new(data, commitment, ViewNumber::new(view), None, PhantomData)
    }

    /// An inclusion proof for `leaf`, with the header at height `child` of `chain` proven under
    /// the block Merkle root in the header at height `root`. The heights of `chain` start at 0.
    fn inclusion_proof(
        chain: &[LeafQueryData<SeqTypes>],
        leaf: &LeafQueryData<SeqTypes>,
        child: usize,
        root: usize,
        anchor: Option<CommittedLeaf>,
    ) -> LeafProof {
        let mut tree = SHA3MerkleTree::new(BLOCK_MERKLE_TREE_HEIGHT);
        for leaf in &chain[..root] {
            tree.push(leaf.block_hash()).unwrap();
        }
        assert_eq!(
            tree.commitment(),
            chain[root].header().block_merkle_tree_root()
        );
        let path = tree.lookup(child as u64).expect_ok().unwrap().1;

        let mut proof = LeafProof::default();
        proof.push(leaf.clone());
        proof.add_inclusion(
            HeaderProof::new(chain[child].header().clone(), path),
            leaf.qc().clone(),
            anchor,
        );
        proof
    }

    /// `leaf` with a `Certificate2` at its own view that names `epoch`.
    fn committed_leaf(leaf: &LeafQueryData<SeqTypes>, epoch: u64) -> CommittedLeaf {
        CommittedLeaf {
            leaf: leaf.leaf().clone(),
            cert2: unsigned_cert2(leaf, *leaf.leaf().view_number(), epoch),
        }
    }

    /// A proof as a dishonest prover might send it: the requested leaf alone, with a 2-chain of
    /// QCs the prover did not derive from the leaves that follow it.
    fn hand_crafted_two_chain(
        leaf: &LeafQueryData<SeqTypes>,
        committing_qc: Certificate,
        deciding_qc: Certificate,
        deciding_leaf: &LeafQueryData<SeqTypes>,
    ) -> LeafProof {
        LeafProof {
            leaves: vec![leaf.leaf().clone()],
            proof: FinalityProof::HotStuff2 {
                committing_qc: Arc::new(committing_qc),
                deciding_qc: Arc::new(deciding_qc),
                deciding_leaf: Box::new(deciding_leaf.leaf().clone()),
            },
        }
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_hotstuff2() {
        let mut proof = LeafProof::default();

        // Insert some leaves, forming a chain.
        let leaves = leaf_chain(1..=3, EPOCH_VERSION).await;
        assert!(!proof.push(leaves[0].clone()));
        assert!(!proof.push(leaves[1].clone()));
        assert!(proof.push(leaves[2].clone()));
        assert_eq!(
            proof
                .verify(LeafProofHint::Quorum(&AlwaysTrueQuorum::new(
                    LEAF_CHAIN_EPOCH_HEIGHT
                )))
                .await
                .unwrap(),
            leaves[0]
        );
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_invalid_qc() {
        let mut proof = LeafProof::default();

        // Insert some leaves, forming a chain.
        let leaves = leaf_chain(1..=3, EPOCH_VERSION).await;
        assert!(!proof.push(leaves[0].clone()));
        assert!(!proof.push(leaves[1].clone()));
        assert!(proof.push(leaves[2].clone()));

        // The proof is otherwise valid...
        assert_eq!(
            proof
                .verify(LeafProofHint::Quorum(&AlwaysTrueQuorum::new(
                    LEAF_CHAIN_EPOCH_HEIGHT
                )))
                .await
                .unwrap(),
            leaves[0]
        );
        // ...but fails if the signatures are not valid.
        proof
            .verify(LeafProofHint::Quorum(&AlwaysFalseQuorum::new(
                LEAF_CHAIN_EPOCH_HEIGHT,
            )))
            .await
            .unwrap_err();
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_assumption() {
        let mut proof = LeafProof::default();

        // Insert a single leaf. We will not be able to provide proofs ending in a leaf chain, but
        // we can return a leaf if the leaf after it is already known to be finalized.
        let leaves = leaf_chain(1..=2, EPOCH_VERSION).await;
        assert!(!proof.push(leaves[0].clone()));
        assert_eq!(
            proof
                .verify(LeafProofHint::assumption(leaves[1].leaf()))
                .await
                .unwrap(),
            leaves[0]
        );
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_no_chain() {
        let mut proof = LeafProof::default();

        // Insert multiple leaves that don't chain. We will not be able to prove these are
        // finalized.
        let leaves = leaf_chain(1..=4, EPOCH_VERSION).await;
        assert!(!proof.push(leaves[0].clone()));
        assert!(!proof.push(leaves[2].clone()));

        // Even if we start from a finalized leave that extends one of the leaves we do have (4,
        // extends 3) we fail to generate a proof because we can't generate a chain from the
        // requested leaf (1) to the finalized leaf (4), since leaf 2 is missing.
        proof
            .verify(LeafProofHint::assumption(leaves[3].leaf()))
            .await
            .unwrap_err();
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_new_protocol_two_chain_rejected() {
        let leaves = leaf_chain(1..=3, NEW_PROTOCOL_VERSION).await;

        // The prover never completes a HotStuff2 chain from new-protocol leaves.
        let mut proof = LeafProof::default();
        assert!(!proof.push(leaves[0].clone()));
        assert!(!proof.push(leaves[1].clone()));
        assert!(!proof.push(leaves[2].clone()));

        // A hand-crafted 2-chain proof fails to verify.
        let proof = hand_crafted_two_chain(
            &leaves[0],
            Certificate::for_parent(leaves[1].leaf()),
            Certificate::for_parent(leaves[2].leaf()),
            &leaves[1],
        );
        let err = proof
            .verify(LeafProofHint::Quorum(&AlwaysTrueQuorum::new(
                LEAF_CHAIN_EPOCH_HEIGHT,
            )))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("HotStuff2 finality proof used for new-protocol leaf"),
            "{err:#}"
        );
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_cutover_two_chain_pre_cutover() {
        // Upgrade at height 3: both QCs predate the cutover, so the 2-chain is valid even though
        // the first new-protocol leaf carries the deciding QC.
        let leaves = leaf_chain_with_upgrade(
            1..=3,
            3,
            Upgrade::new(DRB_AND_HEADER_UPGRADE_VERSION, NEW_PROTOCOL_VERSION),
        )
        .await;
        assert_eq!(leaves[0].header().version(), DRB_AND_HEADER_UPGRADE_VERSION);
        assert_eq!(leaves[1].header().version(), DRB_AND_HEADER_UPGRADE_VERSION);
        assert_eq!(leaves[2].header().version(), NEW_PROTOCOL_VERSION);

        let mut proof = LeafProof::default();
        assert!(!proof.push(leaves[0].clone()));
        assert!(!proof.push(leaves[1].clone()));
        assert!(proof.push(leaves[2].clone()));
        assert!(matches!(proof.proof(), FinalityProof::HotStuff2 { .. }));
        assert_eq!(
            proof
                .verify(LeafProofHint::Quorum(&VersionCheckQuorum::new(
                    leaves.iter().map(|leaf| leaf.leaf().clone()),
                    LEAF_CHAIN_EPOCH_HEIGHT
                )))
                .await
                .unwrap(),
            leaves[0]
        );
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_cutover_two_chain_spanning_rejected() {
        // Upgrade at height 2: the deciding QC forms at the cutover, so the 2-chain must be
        // rejected even though the proven leaf is legacy.
        let leaves = leaf_chain_with_upgrade(
            1..=3,
            2,
            Upgrade::new(DRB_AND_HEADER_UPGRADE_VERSION, NEW_PROTOCOL_VERSION),
        )
        .await;
        assert_eq!(leaves[0].header().version(), DRB_AND_HEADER_UPGRADE_VERSION);
        assert_eq!(leaves[1].header().version(), NEW_PROTOCOL_VERSION);

        // The prover never completes a 2-chain whose deciding QC postdates the cutover.
        let mut proof = LeafProof::default();
        assert!(!proof.push(leaves[0].clone()));
        assert!(!proof.push(leaves[1].clone()));
        assert!(!proof.push(leaves[2].clone()));

        // A hand-crafted spanning 2-chain fails to verify.
        let proof = hand_crafted_two_chain(
            &leaves[0],
            Certificate::for_parent(leaves[1].leaf()),
            Certificate::for_parent(leaves[2].leaf()),
            &leaves[1],
        );
        assert!(matches!(proof.proof(), FinalityProof::HotStuff2 { .. }));
        let err = proof
            .verify(LeafProofHint::Quorum(&VersionCheckQuorum::new(
                leaves.iter().map(|leaf| leaf.leaf().clone()),
                LEAF_CHAIN_EPOCH_HEIGHT,
            )))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("HotStuff2 finality proof spans the new-protocol cutover"),
            "{err:#}"
        );
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_legacy_hotstuff_three_chain() {
        let mut proof = LeafProof::default();

        // Insert some leaves, forming a chain.
        let leaves = leaf_chain(1..=4, LEGACY_VERSION).await;
        assert!(!proof.push(leaves[0].clone()));
        assert!(!proof.push(leaves[1].clone()));
        assert!(!proof.push(leaves[2].clone()));
        assert!(proof.push(leaves[3].clone()));
        assert_eq!(
            proof
                .verify(LeafProofHint::Quorum(&AlwaysTrueQuorum::new(
                    LEAF_CHAIN_EPOCH_HEIGHT
                )))
                .await
                .unwrap(),
            leaves[0]
        );
    }

    /// The finality proof covers the last leaf, but the first leaf is the one returned, so a leaf
    /// chain that runs backwards would return a leaf above the one actually proven.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_backward_leaf_chain_rejected() {
        let mut proof = LeafProof::default();
        let leaves = leaf_chain([100, 1, 2, 3, 4], LEGACY_VERSION).await;
        for leaf in &leaves[..4] {
            assert!(!proof.push(leaf.clone()));
        }
        assert!(proof.push(leaves[4].clone()));
        assert_eq!(proof.leaves().len(), 2);

        let err = proof
            .verify(LeafProofHint::Quorum(&AlwaysTrueQuorum::new(
                LEAF_CHAIN_EPOCH_HEIGHT,
            )))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("does not extend"),
            "unexpected error: {err:#}"
        );
    }

    /// A leader holding a QC for the previous view's leaf can still build on that leaf's parent,
    /// so QCs from consecutive views do not have to sign a leaf and its child.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_two_chain_through_sibling_rejected() {
        let chain = leaf_chain(1..=3, EPOCH_VERSION).await;
        let fork = custom_leaf_chain(Upgrade::trivial(EPOCH_VERSION), 1..=2, |proposal| {
            if proposal.block_header.height() == 2 {
                proposal.view_number = ViewNumber::new(3);
            }
        })
        .await;
        assert_eq!(chain[0], fork[0]);

        for (deciding_leaf, error) in [
            (
                &fork[1],
                "leaf 2 at view 3 does not extend leaf 2 at view 2",
            ),
            (&chain[2], "QC from view 3 does not sign leaf 3 at view 3"),
        ] {
            let proof = hand_crafted_two_chain(
                &chain[1],
                Certificate::non_epoch_change(chain[1].qc().clone()),
                Certificate::non_epoch_change(fork[1].qc().clone()),
                deciding_leaf,
            );
            let err = proof
                .verify(LeafProofHint::Quorum(&AlwaysTrueQuorum::new(
                    LEAF_CHAIN_EPOCH_HEIGHT,
                )))
                .await
                .unwrap_err();
            assert!(err.to_string().contains(error), "unexpected error: {err:#}");
        }
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_three_chain_through_sibling_rejected() {
        let chain = leaf_chain(1..=4, LEGACY_VERSION).await;
        let fork = custom_leaf_chain(Upgrade::trivial(LEGACY_VERSION), 1..=4, |proposal| {
            let height = proposal.block_header.height();
            if height >= 3 {
                proposal.view_number = ViewNumber::new(height + 1);
            }
        })
        .await;
        assert_eq!(chain[1], fork[1]);

        let qc = |leaf: &LeafQueryData<SeqTypes>| {
            Arc::new(Certificate::non_epoch_change(leaf.qc().clone()))
        };
        let through_committing_qc = LeafProof {
            leaves: vec![chain[2].leaf().clone()],
            proof: FinalityProof::HotStuff {
                precommit_qc: qc(&chain[2]),
                committing_qc: qc(&fork[2]),
                deciding_qc: qc(&fork[3]),
                committing_leaf: Box::new(fork[2].leaf().clone()),
                deciding_leaf: Box::new(fork[3].leaf().clone()),
            },
        };
        let through_deciding_qc = LeafProof {
            leaves: vec![chain[1].leaf().clone()],
            proof: FinalityProof::HotStuff {
                precommit_qc: qc(&chain[1]),
                committing_qc: qc(&chain[2]),
                deciding_qc: qc(&fork[2]),
                committing_leaf: Box::new(chain[2].leaf().clone()),
                deciding_leaf: Box::new(chain[3].leaf().clone()),
            },
        };

        for (proof, error) in [
            (
                through_committing_qc,
                "leaf 3 at view 4 does not extend leaf 3 at view 3",
            ),
            (
                through_deciding_qc,
                "QC from view 4 does not sign leaf 4 at view 4",
            ),
        ] {
            let err = proof
                .verify(LeafProofHint::Quorum(&AlwaysTrueQuorum::new(
                    LEAF_CHAIN_EPOCH_HEIGHT,
                )))
                .await
                .unwrap_err();
            assert!(err.to_string().contains(error), "unexpected error: {err:#}");
        }
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_legacy_hotstuff_two_chain_only() {
        let mut proof = LeafProof::default();

        // Insert some leaves, forming a 2-chain but not the 3-chain required to decide in legacy
        // HotStuff.
        let leaves = leaf_chain(1..=3, LEGACY_VERSION).await;
        assert!(!proof.push(leaves[0].clone()));
        assert!(!proof.push(leaves[1].clone()));
        assert!(!proof.push(leaves[2].clone()));
        proof
            .verify(LeafProofHint::Quorum(&AlwaysTrueQuorum::new(
                LEAF_CHAIN_EPOCH_HEIGHT,
            )))
            .await
            .unwrap_err();
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_new_protocol_later_cert2_only_for_last_block_of_epoch() {
        // Epochs of 3 blocks: height 3 is the last block of epoch 1.
        let leaves = leaf_chain(1..=3, NEW_PROTOCOL_VERSION).await;
        let quorum = AlwaysTrueQuorum::new(3);

        // A re-vote commits the epoch's last block at a later view.
        let last = &leaves[2];
        let revote = cert2_proof(last, *last.leaf().view_number() + 2, 1);
        let verified = revote.verify(LeafProofHint::Quorum(&quorum)).await.unwrap();
        assert_eq!(verified.leaf(), last.leaf());

        // No other block is committed at a later view.
        let middle = &leaves[1];
        let proof = cert2_proof(middle, *middle.leaf().view_number() + 2, 1);
        let err = proof
            .verify(LeafProofHint::Quorum(&quorum))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("not the last block of its epoch"),
            "{err:#}"
        );
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_inclusion_under_trusted_leaf() {
        let chain = leaf_chain(0..=5, SLH_DSA_VERSION).await;
        for height in 0..=3 {
            for anchor in height + 2..=5 {
                let proof = inclusion_proof(&chain, &chain[height], height + 1, anchor, None);
                assert_eq!(proof.epoch(LEAF_CHAIN_EPOCH_HEIGHT).unwrap(), None);
                let hint = LeafProofHint::assumption(chain[anchor].leaf());
                assert_eq!(proof.verify(hint).await.unwrap(), chain[height]);
            }
        }
    }

    /// The anchor may be any later leaf of the epoch, and its cert2 is checked.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_inclusion_under_committed_anchor() {
        // Epochs of 3 blocks: leaves 4 to 6 are in epoch 2.
        const EPOCH_HEIGHT: u64 = 3;
        let chain = leaf_chain(0..=6, SLH_DSA_VERSION).await;
        let anchor = committed_leaf(&chain[6], 2);
        let proof = inclusion_proof(&chain, &chain[4], 5, 6, Some(anchor));

        let epoch = proof.epoch(EPOCH_HEIGHT).unwrap();
        assert_eq!(epoch, Some(EpochNumber::new(2)));
        let valid = AlwaysTrueQuorum::new(EPOCH_HEIGHT);
        assert_eq!(
            proof.verify(LeafProofHint::Quorum(&valid)).await.unwrap(),
            chain[4]
        );

        let invalid = AlwaysFalseQuorum::new(EPOCH_HEIGHT);
        let err = proof
            .verify(LeafProofHint::Quorum(&invalid))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("always false quorum"));
    }

    /// The keys of a later epoch prove no leaf of an earlier one, even with a valid cert2.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_inclusion_under_anchor_of_later_epoch() {
        // Epochs of 3 blocks: leaf 5 is in epoch 2.
        let quorum = AlwaysTrueQuorum::new(3);
        let chain = leaf_chain(0..=5, SLH_DSA_VERSION).await;
        for height in 1..=3 {
            let anchor = committed_leaf(&chain[5], 2);
            let proof = inclusion_proof(&chain, &chain[height], height + 1, 5, Some(anchor));
            let err = proof
                .verify(LeafProofHint::Quorum(&quorum))
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("anchor at height 5 is in epoch 2"),
                "{err:#}"
            );
        }
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_inclusion_of_leaf_with_certificates_in_digest_form() {
        let signatures = slh_dsa_signatures();
        let chain = custom_leaf_chain(Upgrade::trivial(SLH_DSA_VERSION), 0..=4, |proposal| {
            proposal.justify_qc.signatures = Some(signatures.clone());
        })
        .await;
        let stripped = LeafQueryData::new(
            chain[2].leaf().clone().strip_signatures().0,
            chain[3].leaf().justify_qc().clone().strip_signatures().0,
        )
        .unwrap();
        assert!(stripped.leaf().has_digest_form());
        assert!(stripped.qc().has_digest_form());
        assert_eq!(stripped.hash(), chain[2].hash());

        let proof = inclusion_proof(&chain, &stripped, 3, 4, None);
        let hint = LeafProofHint::assumption(chain[4].leaf());
        assert_eq!(proof.verify(hint).await.unwrap(), stripped);
    }

    /// The first 0.8 header commits to the last leaf before it. No earlier leaf has a child that
    /// commits to it.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_inclusion_needs_a_child_header_with_the_field() {
        let upgrade = Upgrade::new(TIMEOUT_EPOCH_VERSION, SLH_DSA_VERSION);
        let chain = leaf_chain_with_upgrade(0..=6, 4, upgrade).await;
        assert_eq!(chain[3].header().version(), TIMEOUT_EPOCH_VERSION);
        assert_eq!(chain[4].header().version(), SLH_DSA_VERSION);
        let hint = || LeafProofHint::assumption(chain[6].leaf());

        let proof = inclusion_proof(&chain, &chain[3], 4, 6, None);
        assert_eq!(proof.verify(hint()).await.unwrap(), chain[3]);

        let proof = inclusion_proof(&chain, &chain[2], 3, 6, None);
        let err = proof.verify(hint()).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("does not commit to its parent leaf"),
            "{err:#}"
        );
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_invalid_inclusion_under_trusted_leaf() {
        let chain = leaf_chain(0..=6, SLH_DSA_VERSION).await;
        let fork = custom_leaf_chain(Upgrade::trivial(SLH_DSA_VERSION), 0..=2, |proposal| {
            if proposal.block_header.height() == 2 {
                proposal.view_number = ViewNumber::new(3);
            }
        })
        .await;
        assert_eq!(chain[2].header(), fork[2].header());

        for (proof, anchor, error) in [
            (
                // The same header in another leaf.
                inclusion_proof(&chain, &fork[2], 3, 6, None),
                6,
                "commits to parent leaf",
            ),
            (
                inclusion_proof(&chain, &chain[2], 4, 6, None),
                6,
                "inclusion proof for leaf 2 has the header at height 4",
            ),
            (
                inclusion_proof(&chain, &chain[2], 3, 5, None),
                6,
                "incorrect proof",
            ),
            (
                inclusion_proof(&chain, &chain[2], 3, 6, None),
                3,
                "anchor at height 3 is too low",
            ),
        ] {
            let hint = LeafProofHint::assumption(chain[anchor].leaf());
            let err = proof.verify(hint).await.unwrap_err();
            assert!(format!("{err:#}").contains(error), "{err:#}");
        }
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_invalid_inclusion_under_committed_anchor() {
        // Epochs of 3 blocks: leaves 4 to 6 are in epoch 2.
        let quorum = AlwaysTrueQuorum::new(3);
        let chain = leaf_chain(0..=6, SLH_DSA_VERSION).await;
        let for_another_leaf = CommittedLeaf {
            cert2: unsigned_cert2(&chain[5], 6, 2),
            leaf: chain[6].leaf().clone(),
        };

        for (anchor, root, error) in [
            (
                committed_leaf(&chain[6], 1),
                6,
                "cert2 epoch 1 does not match the leaf's epoch 2",
            ),
            (
                for_another_leaf,
                6,
                "cert2 leaf commitment does not match leaf",
            ),
            (
                committed_leaf(&chain[5], 2),
                6,
                "anchor at height 5 is too low",
            ),
        ] {
            let proof = inclusion_proof(&chain, &chain[4], 5, root, Some(anchor));
            let err = proof
                .verify(LeafProofHint::Quorum(&quorum))
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains(error), "{err:#}");
        }
    }

    /// A prover cannot have its own anchor used in place of the leaf the client trusts, nor claim
    /// that the client trusts an anchor when it supplied a quorum.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_inclusion_with_wrong_hint() {
        let chain = leaf_chain(0..=5, SLH_DSA_VERSION).await;
        let quorum = AlwaysTrueQuorum::new(LEAF_CHAIN_EPOCH_HEIGHT);

        let anchor = committed_leaf(&chain[5], 1);
        let committed = inclusion_proof(&chain, &chain[2], 3, 5, Some(anchor));
        let err = committed
            .verify(LeafProofHint::assumption(chain[5].leaf()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("wrong hint"), "{err:#}");

        let assumed = inclusion_proof(&chain, &chain[2], 3, 5, None);
        let err = assumed
            .verify(LeafProofHint::Quorum(&quorum))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("wrong hint"), "{err:#}");
    }

    /// The binary encoding names a variant by its position, so old clients only keep decoding the
    /// proofs they know if a new variant comes last.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_finality_proof_encoding() {
        type V1Serializer = Serializer<StaticVersion<0, 1>>;

        let chain = leaf_chain(0..=5, SLH_DSA_VERSION).await;
        let tag = |proof: &FinalityProof| V1Serializer::serialize(proof).unwrap()[4..8].to_vec();
        assert_eq!(tag(&FinalityProof::Assumption), [0; 4]);
        assert_eq!(tag(cert2_proof(&chain[2], 2, 1).proof()), [2, 0, 0, 0]);

        for anchor in [None, Some(committed_leaf(&chain[5], 1))] {
            let proof = inclusion_proof(&chain, &chain[2], 3, 5, anchor);
            assert_eq!(tag(proof.proof()), [4, 0, 0, 0]);

            let bytes = V1Serializer::serialize(&proof).unwrap();
            let decoded: LeafProof = V1Serializer::deserialize(&bytes).unwrap();
            assert_eq!(decoded, proof);
            let json = serde_json::to_string(&proof).unwrap();
            assert_eq!(serde_json::from_str::<LeafProof>(&json).unwrap(), proof);
        }
    }
}
