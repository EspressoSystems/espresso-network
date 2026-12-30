#![cfg(any(test, feature = "testing"))]

use std::{
    cmp::max,
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
    sync::Arc,
};

use alloy::primitives::{Address, U256};
use anyhow::{Context, Result, bail, ensure};
use async_lock::Mutex;
use committable::{Commitment, Committable};
use derivative::Derivative;
use espresso_types::{
    BLOCK_MERKLE_TREE_HEIGHT, BlockMerkleTree, Certificate2, EpochVersion, Header, Leaf2,
    NamespaceId, NodeState, NsProof, Payload, PrivKey, PubKey, RegisteredValidatorMap, SeqTypes,
    StakeTableHash, StakeTableState, Transaction,
    testing::{slh_dsa_key_bytes, slh_dsa_key_update},
    v0_3::{AuthenticatedValidator, RegisteredValidator, StakeTableEvent, consensus_scheme},
};
use futures::{FutureExt, future::BoxFuture};
use hotshot_contract_adapter::sol_types::StakeTableV4::{
    Delegated, P2pAddrUpdated, ValidatorRegistered, X25519KeyUpdated,
};
use hotshot_query_service_types::{
    availability::{LeafHash, LeafId, LeafQueryData},
    node::{BlockHash, BlockId},
};
use hotshot_types::{
    addr::NetAddr,
    consensus_signature::ConsensusQc,
    data::{
        EpochNumber, QuorumProposal2, QuorumProposalWrapper, VidCommitment, VidCommon, ViewNumber,
        vid_commitment,
    },
    message::UpgradeLock,
    signature_key::{BLSPubKey, SchnorrPubKey},
    simple_certificate::{NextEpochQuorumCertificate2, QuorumCertificate2, UpgradeCertificate},
    simple_vote::{
        NextEpochQuorumData2, QuorumData2, UpgradeProposalData, VersionedVoteData, Vote2Data,
    },
    slh_dsa::{CertificateParams, SlhDsaPrivKey, SlhDsaQc},
    stake_table::{StakeTableEntry, supermajority_threshold},
    traits::{
        block_contents::{BlockPayload as _, EncodeBytes},
        signature_key::{SchemeId, SignatureKey, StateSignatureKey},
    },
    utils::{epoch_from_block_number, is_epoch_transition, is_ge_epoch_root, root_block_in_epoch},
    vid::avidm::init_avidm_param,
    vote::Certificate as _,
    x25519,
};
use jf_merkle_tree_compat::{
    AppendableMerkleTreeScheme, MerkleTreeScheme, prelude::SHA3MerkleTree,
};
use rand::RngCore;
use vbs::version::{StaticVersionType, Version};
use versions::{
    DRB_AND_HEADER_UPGRADE_VERSION, EPOCH_VERSION, FEE_VERSION, NEW_PROTOCOL_VERSION, Upgrade,
    version,
};

use crate::{
    client::Client,
    consensus::{
        header::HeaderProof,
        leaf::LeafProof,
        namespace::NamespaceProof,
        payload::PayloadProof,
        quorum::{Certificate, Quorum},
    },
    state::Genesis,
    storage::LeafRequest,
};

pub const ENABLE_EPOCHS: Upgrade = Upgrade::new(FEE_VERSION, DRB_AND_HEADER_UPGRADE_VERSION);

pub const LEGACY_VERSION: Version = FEE_VERSION;

/// Extract a chain of QCs from a chain of leaves.
///
/// The resulting QC chain will be one shorter than the leaf chain, and will justify the finality of
/// the leaf _preceding_ this leaf chain, since we extract QCs from the justifying QC of each leaf.
pub fn qc_chain_from_leaf_chain<'a>(
    leaves: impl IntoIterator<Item = &'a LeafQueryData<SeqTypes>>,
) -> Vec<Certificate> {
    leaves
        .into_iter()
        .map(|leaf| Certificate::for_parent(leaf.leaf()))
        .collect()
}

/// Construct a valid leaf chain for the given height range.
pub async fn leaf_chain(
    range: impl IntoIterator<Item = u64>,
    base: Version,
) -> Vec<LeafQueryData<SeqTypes>> {
    custom_leaf_chain(Upgrade::trivial(base), range, |_| {}).await
}

/// Construct a valid leaf chain for the given height range.
///
/// The chain will upgrade from `base` to `upgrade` at height `upgrade_height`.
pub async fn leaf_chain_with_upgrade(
    range: impl IntoIterator<Item = u64>,
    upgrade_height: u64,
    upgrade: Upgrade,
) -> Vec<LeafQueryData<SeqTypes>> {
    custom_leaf_chain_with_upgrade(range, upgrade_height, upgrade, |_| {}).await
}

/// Construct a customized leaf chain for the given height range.
///
/// The chain will upgrade from `base` to `upgrade` at height `upgrade_height`.
pub async fn custom_leaf_chain_with_upgrade(
    range: impl IntoIterator<Item = u64>,
    upgrade_height: u64,
    upgrade: Upgrade,
    map: impl Fn(&mut QuorumProposal2<SeqTypes>),
) -> Vec<LeafQueryData<SeqTypes>> {
    custom_leaf_chain_with_upgrades(
        range,
        upgrade.base,
        &[(upgrade_height, upgrade.target)],
        map,
    )
    .await
}

/// Construct a customized leaf chain which starts at `base` and takes each `(height, version)`
/// upgrade in turn, every leaf before an upgrade carrying the certificate announcing it.
pub async fn custom_leaf_chain_with_upgrades(
    range: impl IntoIterator<Item = u64>,
    base: Version,
    upgrades: &[(u64, Version)],
    map: impl Fn(&mut QuorumProposal2<SeqTypes>),
) -> Vec<LeafQueryData<SeqTypes>> {
    let mut steps = vec![];
    let mut old_version = base;
    for &(upgrade_height, new_version) in upgrades {
        steps.push(UpgradeStep::new(old_version, new_version, upgrade_height).await);
        old_version = new_version;
    }

    custom_leaf_chain(Upgrade::new(base, old_version), range, |proposal| {
        let height = proposal.block_header.height();
        if let Some(step) = steps.iter().rfind(|step| step.height <= height) {
            let block_merkle_tree_root = proposal.block_header.block_merkle_tree_root();
            proposal.block_header = step.header.clone();
            *proposal.block_header.height_mut() = height;
            *proposal.block_header.block_merkle_tree_root_mut() = block_merkle_tree_root;
            bind_header_to_parent(&mut proposal.block_header, &proposal.justify_qc);
        }
        proposal.upgrade_certificate = steps
            .iter()
            .find(|step| height < step.height)
            .map(|step| step.cert.clone());
        map(proposal);
    })
    .await
}

struct UpgradeStep {
    height: u64,
    header: Header,
    cert: UpgradeCertificate<SeqTypes>,
}

impl UpgradeStep {
    async fn new(old_version: Version, new_version: Version, height: u64) -> Self {
        let upgrade_leaf: Leaf2 = Leaf2::genesis(
            &Default::default(),
            &NodeState::mock()
                .with_genesis_version(new_version)
                .with_current_version(new_version),
            old_version,
        )
        .await;
        let upgrade_data = UpgradeProposalData {
            old_version,
            new_version,
            new_version_hash: Default::default(),
            old_version_last_view: ViewNumber::new(height - 1),
            new_version_first_view: ViewNumber::new(height),
            decide_by: ViewNumber::new(height),
        };
        let upgrade_commit = upgrade_data.commit();
        let cert = UpgradeCertificate::new(
            upgrade_data,
            upgrade_commit,
            ViewNumber::new(height),
            Default::default(),
            Default::default(),
        );
        Self {
            height,
            header: upgrade_leaf.block_header().clone(),
            cert,
        }
    }
}

/// Construct a customized leaf chain for the given height range.
pub async fn custom_leaf_chain(
    upgrade: Upgrade,
    range: impl IntoIterator<Item = u64>,
    map: impl Fn(&mut QuorumProposal2<SeqTypes>),
) -> Vec<LeafQueryData<SeqTypes>> {
    let node_state = NodeState::mock()
        .with_genesis_version(upgrade.base)
        .with_current_version(upgrade.base);
    let genesis_leaf: Leaf2 = Leaf2::genesis(&Default::default(), &node_state, upgrade.base).await;
    tracing::info!(?genesis_leaf, "leaf chain");

    let mut qc = QuorumCertificate2::genesis(&Default::default(), &node_state, upgrade).await;
    let mut quorum_proposal = QuorumProposalWrapper::<SeqTypes> {
        proposal: QuorumProposal2::<SeqTypes> {
            epoch: None,
            block_header: genesis_leaf.block_header().clone(),
            view_number: genesis_leaf.view_number(),
            justify_qc: qc.clone(),
            upgrade_certificate: None,
            view_change_evidence: None,
            next_drb_result: None,
            next_epoch_justify_qc: None,
            state_cert: None,
        },
    };

    let mut block_merkle_tree = BlockMerkleTree::new(BLOCK_MERKLE_TREE_HEIGHT);
    let mut leaves = vec![];
    for height in range {
        *quorum_proposal.proposal.block_header.height_mut() = height;
        *quorum_proposal
            .proposal
            .block_header
            .block_merkle_tree_root_mut() = block_merkle_tree.commitment();
        bind_header_to_parent(
            &mut quorum_proposal.proposal.block_header,
            &quorum_proposal.proposal.justify_qc,
        );
        quorum_proposal.proposal.view_number = ViewNumber::new(height);
        map(&mut quorum_proposal.proposal);
        let leaf = Leaf2::from_quorum_proposal(&quorum_proposal);

        qc.view_number = leaf.view_number();
        qc.data.leaf_commit = Committable::commit(&leaf);
        if leaf.block_header().version() >= EPOCH_VERSION {
            qc.data.block_number = Some(height);
            // Only the QC gets an epoch, pinned at 1 since these chains are indexed by view; the
            // proposal's `epoch` stays `None`, so the leaves carry none.
            qc.data.epoch.get_or_insert(EpochNumber::new(1));
        }

        block_merkle_tree
            .push(leaf.block_header().commit())
            .unwrap();
        leaves.push(LeafQueryData::new(leaf, qc.clone()).unwrap());
        quorum_proposal.proposal.justify_qc = qc.clone();
    }

    leaves
}

/// Name the leaf `justify_qc` certifies as the parent, in a header of a version that has the field.
fn bind_header_to_parent(header: &mut Header, justify_qc: &QuorumCertificate2<SeqTypes>) {
    if let Some(parent_leaf) = header.parent_leaf_commitment_mut() {
        *parent_leaf = justify_qc.data.leaf_commit;
    }
}

/// Construct a valid leaf chain during which the epoch advances.
pub async fn epoch_change_leaf_chain(
    range: impl IntoIterator<Item = u64>,
    epoch_height: u64,
    version: Version,
) -> Vec<LeafQueryData<SeqTypes>> {
    custom_epoch_change_leaf_chain(range, epoch_height, version, |_| {}).await
}

/// Construct a customized leaf chain during which the epoch advances.
pub async fn custom_epoch_change_leaf_chain(
    range: impl IntoIterator<Item = u64>,
    epoch_height: u64,
    version: Version,
    map: impl Fn(&mut QuorumProposal2<SeqTypes>),
) -> Vec<LeafQueryData<SeqTypes>> {
    custom_leaf_chain(Upgrade::trivial(version), range, |proposal| {
        if is_epoch_transition(proposal.block_header.height(), epoch_height) {
            let data: NextEpochQuorumData2<SeqTypes> = proposal.justify_qc.data.into();
            let commit = data.commit();
            proposal.next_epoch_justify_qc = Some(NextEpochQuorumCertificate2::new(
                data,
                commit,
                proposal.justify_qc.view_number,
                Default::default(),
                Default::default(),
            ));
            map(proposal);
        }
    })
    .await
}

/// SLH-DSA signatures by a new key, over a message no certificate is for.
///
/// Unlike no signatures, they give a certificate a digest form.
pub fn slh_dsa_signatures() -> ConsensusQc {
    let key = SlhDsaPrivKey::generate().unwrap();
    let entries = [StakeTableEntry {
        stake_key: key.public_key(),
        stake_amount: U256::ONE,
    }];
    let params = CertificateParams {
        entries: &entries,
        threshold: U256::ONE,
    };
    let signatures = BTreeMap::from([(0, key.sign(b"any message").unwrap())]);
    ConsensusQc::SlhDsa(SlhDsaQc::assemble(&params, &signatures).unwrap())
}

/// The epoch height for the chains [`custom_leaf_chain`] builds.
///
/// Their certificates pin epoch 1, so every height they use lies in the first epoch.
pub const LEAF_CHAIN_EPOCH_HEIGHT: u64 = 1000;

/// A quorum which accepts every signature.
#[derive(Clone, Copy, Debug)]
pub struct AlwaysTrueQuorum {
    epoch_height: u64,
}

impl AlwaysTrueQuorum {
    pub fn new(epoch_height: u64) -> Self {
        Self { epoch_height }
    }
}

impl Quorum for AlwaysTrueQuorum {
    async fn verify_static<V: StaticVersionType + 'static>(&self, _: &Certificate) -> Result<()> {
        Ok(())
    }

    async fn verify_cert2_static<V: StaticVersionType + 'static>(
        &self,
        _: &Certificate2<SeqTypes>,
    ) -> Result<()> {
        Ok(())
    }

    fn epoch_height(&self) -> u64 {
        self.epoch_height
    }
}

/// A quorum which rejects every signature.
#[derive(Clone, Copy, Debug)]
pub struct AlwaysFalseQuorum {
    epoch_height: u64,
}

impl AlwaysFalseQuorum {
    pub fn new(epoch_height: u64) -> Self {
        Self { epoch_height }
    }
}

impl Quorum for AlwaysFalseQuorum {
    async fn verify_static<V: StaticVersionType + 'static>(&self, _: &Certificate) -> Result<()> {
        bail!("always false quorum");
    }

    async fn verify_cert2_static<V: StaticVersionType + 'static>(
        &self,
        _: &Certificate2<SeqTypes>,
    ) -> Result<()> {
        bail!("always false quorum");
    }

    fn epoch_height(&self) -> u64 {
        self.epoch_height
    }
}

/// A quorum which verifies that calls to `verify` use the correct version, but does not check
/// signatures.
#[derive(Clone, Debug, Default)]
pub struct VersionCheckQuorum {
    leaves: HashMap<Commitment<Leaf2>, Leaf2>,
    epoch_height: u64,
}

impl VersionCheckQuorum {
    pub fn new(leaves: impl IntoIterator<Item = Leaf2>, epoch_height: u64) -> Self {
        Self {
            leaves: leaves
                .into_iter()
                .map(|leaf| (leaf.commit(), leaf))
                .collect(),
            epoch_height,
        }
    }
}

impl Quorum for VersionCheckQuorum {
    async fn verify_static<V: StaticVersionType + 'static>(
        &self,
        cert: &Certificate,
    ) -> anyhow::Result<()> {
        let leaf = self
            .leaves
            .get(&cert.leaf_commit())
            .context(format!("unknown leaf {}", cert.leaf_commit()))?;
        ensure!(
            leaf.block_header().version() == version(V::MAJOR, V::MINOR),
            "version mismatch: leaf has version {}, but verifier is using version {}",
            leaf.block_header().version(),
            V::version()
        );
        Ok(())
    }

    async fn verify_cert2_static<V: StaticVersionType + 'static>(
        &self,
        _: &Certificate2<SeqTypes>,
    ) -> Result<()> {
        Ok(())
    }

    fn epoch_height(&self) -> u64 {
        self.epoch_height
    }
}

/// A quorum which verifies that epoch change QCs are provided, but does not check signatures.
#[derive(Clone, Debug, Default)]
pub struct EpochChangeQuorum {
    epoch_height: u64,
}

impl EpochChangeQuorum {
    pub fn new(epoch_height: u64) -> Self {
        Self { epoch_height }
    }
}

impl Quorum for EpochChangeQuorum {
    async fn verify_static<V: StaticVersionType + 'static>(
        &self,
        cert: &Certificate,
    ) -> anyhow::Result<()> {
        if V::version() >= EpochVersion::version() {
            cert.verify_next_epoch_qc(self.epoch_height)?;
        }
        Ok(())
    }

    async fn verify_cert2_static<V: StaticVersionType + 'static>(
        &self,
        _: &Certificate2<SeqTypes>,
    ) -> Result<()> {
        Ok(())
    }

    fn epoch_height(&self) -> u64 {
        self.epoch_height
    }
}

#[derive(Clone, Debug)]
pub struct TestClient {
    inner: Arc<Mutex<InnerTestClient>>,
    epoch_height: u64,
}

impl Default for TestClient {
    fn default() -> Self {
        Self {
            inner: Default::default(),
            epoch_height: 100,
        }
    }
}

#[derive(Clone, Debug, Derivative)]
#[derivative(Default)]
struct InnerTestClient {
    leaves: Vec<LeafQueryData<SeqTypes>>,
    payloads: Vec<Payload>,
    // Use an appendable `MerkleTree` rather than a `BlockMerkleTree` (which is a
    // `LightweightMerkleTree`) so we can look up paths for previously inserted elements.
    merkle_trees: Vec<SHA3MerkleTree<BlockHash<SeqTypes>>>,
    leaf_hashes: HashMap<LeafHash<SeqTypes>, usize>,
    block_hashes: HashMap<BlockHash<SeqTypes>, usize>,
    payload_hashes: HashMap<VidCommitment, usize>,
    missing_leaves: HashSet<usize>,
    invalid_proofs: HashSet<usize>,
    swapped_leaves: HashMap<usize, usize>,
    invalid_payloads: HashSet<usize>,
    omitted_namespace_proofs: HashSet<usize>,
    quorum: Vec<(PrivKey, AuthenticatedValidator<BLSPubKey>)>,
    #[derivative(Default(value = "3"))]
    first_epoch_with_dynamic_stake_table: u64,
    missing_quorums: HashSet<u64>,
    invalid_quorums: HashSet<u64>,
    mock_block_height: Option<u64>,
    view_gaps: HashSet<usize>,
    corrupt_next_epoch_qc: bool,
    /// `(height, target)`: leaves at heights `>= height` use `target`; earlier use
    /// `DRB_AND_HEADER_UPGRADE_VERSION`.
    upgrade: Option<(u64, Version)>,
    /// `Certificate2` finality proofs for new-protocol leaves, by height.
    cert2s: HashMap<usize, Certificate2<SeqTypes>>,
    /// If set, fail leaf proof requests whose `finalized` hint exceeds this distance.
    max_finalized_hint_distance: Option<u64>,
    /// If set, prove every leaf by signatures, whatever leaf the client trusts.
    ignore_finalized_hints: bool,
    /// If set, fail leaf ranges requests, like a server that predates the endpoint.
    fail_leaf_ranges: bool,
    /// If set, fail payload proof ranges requests, like a server that predates the endpoint.
    fail_payload_proof_ranges: bool,
    /// If set, fail header proofs, like a server that pruned the root's merklized state.
    fail_header_proofs: bool,
    /// How many header proofs were asked for.
    header_proof_requests: usize,
    /// Epochs whose registrations are served in reverse order, as a malicious server can
    /// without changing the stake table hash.
    reordered_registrations: HashSet<u64>,
    /// Whether validators register a network key and address, as selection asks for from
    /// `NEW_PROTOCOL_VERSION` on.
    network_info: bool,
    /// Whether validators register an SLH-DSA key too, and sign with it in each epoch whose stake
    /// table is selected at 0.8.
    slh_dsa: bool,
    /// Whether `cert2` serves the `Certificate2`s in `cert2s`, rather than reporting none.
    serve_cert2s: bool,
}

impl InnerTestClient {
    fn version_at(&self, height: u64) -> Version {
        match self.upgrade {
            Some((h, target)) if height >= h => target,
            _ => DRB_AND_HEADER_UPGRADE_VERSION,
        }
    }

    /// The scheme that `epoch` signs with, which the version of its snapshot root decides.
    fn scheme_for_epoch(&self, epoch: EpochNumber, epoch_height: u64) -> SchemeId {
        if !self.slh_dsa || *epoch < self.first_epoch_with_dynamic_stake_table {
            return SchemeId::Bls;
        }
        let root = root_block_in_epoch(*epoch - 2, epoch_height);
        consensus_scheme(self.version_at(root))
    }

    fn quorum_for_epoch(&mut self, epoch: u64) -> &[(PrivKey, AuthenticatedValidator<BLSPubKey>)] {
        // For testing purposes, we will say that one new node joins the quorum each epoch. The
        // static stake table used before the first epoch with dynamic stake is the same as the
        // stake table used in that epoch.
        let quorum_size = max(epoch, self.first_epoch_with_dynamic_stake_table) as usize;

        while self.quorum.len() < quorum_size {
            let (stake_table_key, priv_key) = BLSPubKey::generated_from_seed_indexed(
                Default::default(),
                self.quorum.len() as u64,
            );
            let (state_ver_key, _) = SchnorrPubKey::generated_from_seed_indexed(
                Default::default(),
                self.quorum.len() as u64,
            );
            let slh_dsa_key = self
                .slh_dsa
                .then(|| SlhDsaPrivKey::from_seed(&[self.quorum.len() as u8; 48]).unwrap());
            let slh_dsa_pub_key = slh_dsa_key.as_ref().map(slh_dsa_key_bytes);
            let priv_key = PrivKey::new(priv_key.bls().clone(), slh_dsa_key);
            let stake = U256::from(self.quorum.len() + 1) * U256::from(1_000_000_000u128);
            // Accounts increase in registration order, so the committee is listed alike
            // before and from `CANONICAL_STAKE_TABLE_ORDER_VERSION` on.
            let index = (self.quorum.len() as u64 + 1).to_be_bytes();
            let mut x25519_key = [1u8; 32];
            x25519_key[..8].copy_from_slice(&index);
            let validator: AuthenticatedValidator<BLSPubKey> = RegisteredValidator {
                account: Address::left_padding_from(&index),
                stake_table_key: Some(stake_table_key),
                state_ver_key: Some(state_ver_key),
                stake,
                commission: 1,
                delegators: [(Address::random(), stake)].into_iter().collect(),
                authenticated: true,
                x25519_key: self
                    .network_info
                    .then(|| x25519::PublicKey::try_from(x25519_key.as_slice()).unwrap()),
                p2p_addr: self
                    .network_info
                    .then(|| "127.0.0.1:9000".parse::<NetAddr>().unwrap()),
                slh_dsa_key: slh_dsa_pub_key,
            }
            .try_into()
            .expect("authenticated validator");
            self.quorum.push((priv_key, validator));
        }

        &self.quorum[..quorum_size]
    }

    /// The event that registers the SLH-DSA key of `validator`, if it has one.
    fn slh_dsa_registration(
        &self,
        validator: &AuthenticatedValidator<BLSPubKey>,
    ) -> Option<StakeTableEvent> {
        let (key, _) = self
            .quorum
            .iter()
            .find(|(_, member)| member.account == validator.account)?;
        let update = slh_dsa_key_update(validator.account, key.slh_dsa()?);
        Some(StakeTableEvent::SlhDsaKeyUpdate(update))
    }

    fn stake_table_hash(&mut self, epoch: u64) -> StakeTableHash {
        let quorum = self.quorum_for_epoch(epoch);
        let mut validators = RegisteredValidatorMap::default();
        let mut used_bls_keys = HashSet::default();
        let mut used_schnorr_keys = HashSet::default();
        let mut used_x25519_keys = HashSet::default();
        let mut used_slh_dsa_keys = HashSet::default();
        for (_, validator) in quorum {
            validators.insert(validator.account, validator.clone().into());
            used_bls_keys.insert(validator.stake_table_key.unwrap());
            used_schnorr_keys.insert(validator.state_ver_key().clone());
            used_x25519_keys.extend(validator.x25519_key);
            used_slh_dsa_keys.extend(validator.slh_dsa_key);
        }

        let state = StakeTableState::new(
            validators,
            Default::default(),
            used_bls_keys,
            used_schnorr_keys,
            used_x25519_keys,
            used_slh_dsa_keys,
        );
        state.commit()
    }

    async fn leaf(
        &mut self,
        height: usize,
        epoch_height: u64,
        mut payload: Option<Vec<Transaction>>,
    ) -> LeafQueryData<SeqTypes> {
        for i in self.leaves.len()..=height {
            let epoch = EpochNumber::new(epoch_from_block_number(i as u64, epoch_height));
            let view_offset = self.view_gaps.iter().filter(|&&g| g < i).count() as u64;
            let view_number = ViewNumber::new(i as u64 + view_offset);

            let upgrade = Upgrade::trivial(self.version_at(i as u64));
            let node_state = NodeState::mock_v3().with_genesis_version(upgrade.base);
            let (justify_qc, mt) = if i == 0 {
                (
                    QuorumCertificate2::genesis(&Default::default(), &node_state, upgrade).await,
                    SHA3MerkleTree::new(BLOCK_MERKLE_TREE_HEIGHT),
                )
            } else {
                let parent = &self.leaves[i - 1];
                let mut mt = self.merkle_trees[i - 1].clone();
                mt.push(parent.block_hash()).unwrap();
                (parent.qc().clone(), mt)
            };

            let random_transactions = vec![Transaction::random(&mut rand::thread_rng())];
            let transactions = if i == height {
                payload.take().unwrap_or(random_transactions)
            } else {
                random_transactions
            };
            tracing::debug!(?transactions, "generated block {i}");
            let (payload, ns_table) =
                Payload::from_transactions_sync(&transactions, node_state.chain_config).unwrap();
            let payload_comm = vid_commitment(
                &payload.encode(),
                &ns_table.encode(),
                self.quorum_for_epoch(*epoch).len(),
                upgrade.base,
            );

            let mut block_header = Leaf2::genesis(&Default::default(), &node_state, upgrade.base)
                .await
                .block_header()
                .clone();
            *block_header.height_mut() = i as u64;
            *block_header.block_merkle_tree_root_mut() = mt.commitment();
            bind_header_to_parent(&mut block_header, &justify_qc);
            *block_header.payload_commitment_mut() = payload_comm;
            *block_header.ns_table_mut() = ns_table;
            if *epoch + 1 >= self.first_epoch_with_dynamic_stake_table
                && is_ge_epoch_root(block_header.height(), epoch_height)
            {
                assert!(block_header.set_next_stake_table_hash(self.stake_table_hash(*epoch + 1)));
            }
            // As in production, a leaf carries a next-epoch justify QC exactly when the block
            // justified by its QC (the parent) is part of an epoch transition, and that QC is
            // signed by the epoch after the parent's. New-protocol leaves never carry one:
            // epoch changes there are justified by `Certificate2`, and the `Leaf2`
            // representation always has `next_epoch_justify_qc: None`.
            let next_epoch_justify_qc = if i > 0
                && self.version_at(i as u64) < NEW_PROTOCOL_VERSION
                && is_epoch_transition(i as u64 - 1, epoch_height)
            {
                let parent_qc = self.leaves[i - 1].qc().clone();
                let parent_epoch = epoch_from_block_number(i as u64 - 1, epoch_height);
                let parent_upgrade = Upgrade::trivial(self.version_at(i as u64 - 1));
                let data: NextEpochQuorumData2<SeqTypes> = parent_qc.data.into();
                let versioned_commit = VersionedVoteData::new_infallible(
                    data.clone(),
                    parent_qc.view_number,
                    &UpgradeLock::<SeqTypes>::new(parent_upgrade),
                )
                .commit();
                let commit_bytes: [u8; 32] = versioned_commit.into();

                let (next_keys, next_validators): (Vec<_>, Vec<_>) = self
                    .quorum_for_epoch(parent_epoch + 1)
                    .iter()
                    .cloned()
                    .unzip();
                let mut next_entries = vec![];
                let mut next_total = U256::ZERO;
                for validator in &next_validators {
                    next_entries.push(StakeTableEntry {
                        stake_key: validator.stake_table_key.unwrap().into(),
                        stake_amount: validator.stake,
                    });
                    next_total += validator.stake;
                }
                let next_pp =
                    PubKey::public_parameter(&next_entries, supermajority_threshold(next_total));
                let sign_bytes: [u8; 32] = if self.corrupt_next_epoch_qc {
                    [0xCC; 32]
                } else {
                    *versioned_commit.as_ref()
                };
                let next_sigs = next_keys
                    .iter()
                    .map(|key| PubKey::sign(key, &sign_bytes, SchemeId::Bls).unwrap())
                    .enumerate()
                    .collect::<BTreeMap<_, _>>();
                let next_signature = PubKey::assemble(&next_pp, &next_sigs).unwrap();

                Some(NextEpochQuorumCertificate2::new(
                    data,
                    Commitment::from_raw(commit_bytes),
                    parent_qc.view_number,
                    Some(next_signature),
                    Default::default(),
                ))
            } else {
                None
            };
            let quorum_proposal = QuorumProposalWrapper::<SeqTypes> {
                proposal: QuorumProposal2::<SeqTypes> {
                    epoch: Some(epoch),
                    block_header,
                    view_number,
                    justify_qc,
                    upgrade_certificate: None,
                    view_change_evidence: None,
                    next_drb_result: None,
                    next_epoch_justify_qc,
                    state_cert: None,
                },
            };
            let leaf = Leaf2::from_quorum_proposal(&quorum_proposal);
            let qc = self.sign_leaf(&leaf, epoch, epoch_height);

            // New-protocol finality uses a `Certificate2` over `Vote2Data` instead of a
            // HotStuff2 2-chain.
            if upgrade.base >= NEW_PROTOCOL_VERSION {
                let vote2_data = Vote2Data {
                    leaf_commit: leaf.commit(),
                    epoch,
                    block_number: i as u64,
                };
                let cert2 = self.sign_cert2(vote2_data, view_number, epoch_height);
                self.cert2s.insert(i, cert2);
            }

            let leaf = LeafQueryData::new(leaf, qc).unwrap();
            self.leaf_hashes.insert(leaf.hash(), i);
            self.block_hashes.insert(leaf.block_hash(), i);
            self.payload_hashes.entry(leaf.payload_hash()).or_insert(i);
            self.leaves.push(leaf);
            self.payloads.push(payload);
            self.merkle_trees.push(mt);
        }

        self.leaves[height].clone()
    }

    /// The QC over `leaf`, signed by the whole quorum of `epoch`.
    fn sign_leaf(
        &mut self,
        leaf: &Leaf2,
        epoch: EpochNumber,
        epoch_height: u64,
    ) -> QuorumCertificate2<SeqTypes> {
        let upgrade = Upgrade::trivial(self.version_at(leaf.height()));
        let quorum_data = QuorumData2 {
            leaf_commit: leaf.commit(),
            epoch: Some(epoch),
            block_number: Some(leaf.height()),
        };
        let quorum_data_comm = VersionedVoteData::new_infallible(
            quorum_data,
            leaf.view_number(),
            &UpgradeLock::<SeqTypes>::new(upgrade),
        )
        .commit();
        let assembled = self.signatures(epoch, epoch_height, quorum_data_comm.as_ref());
        QuorumCertificate2::create_signed_certificate(
            quorum_data_comm,
            quorum_data,
            assembled,
            leaf.view_number(),
        )
    }

    /// A `Certificate2` over `data`, signed by the whole quorum of `data.epoch`.
    fn sign_cert2(
        &mut self,
        data: Vote2Data<SeqTypes>,
        view_number: ViewNumber,
        epoch_height: u64,
    ) -> Certificate2<SeqTypes> {
        let upgrade = Upgrade::trivial(self.version_at(data.block_number));
        let data_comm = VersionedVoteData::new_infallible(
            data.clone(),
            view_number,
            &UpgradeLock::<SeqTypes>::new(upgrade),
        )
        .commit();
        let signature = self.signatures(data.epoch, epoch_height, data_comm.as_ref());
        Certificate2::<SeqTypes>::create_signed_certificate(data_comm, data, signature, view_number)
    }

    /// The signatures of the whole quorum of `epoch` on `message`.
    fn signatures(&mut self, epoch: EpochNumber, epoch_height: u64, message: &[u8]) -> ConsensusQc {
        let scheme = self.scheme_for_epoch(epoch, epoch_height);
        let mut entries = vec![];
        let mut signatures = BTreeMap::new();
        for (i, (key, validator)) in self.quorum_for_epoch(*epoch).iter().enumerate() {
            entries.push(StakeTableEntry {
                stake_key: PubKey::from_private_for(key, scheme).unwrap(),
                stake_amount: validator.stake,
            });
            signatures.insert(i, PubKey::sign(key, message, scheme).unwrap());
        }
        let total_stake = entries.iter().map(|entry| entry.stake_amount).sum();
        let pp = PubKey::public_parameter(&entries, supermajority_threshold(total_stake));
        PubKey::assemble(&pp, &signatures).unwrap()
    }

    fn leaf_height(&self, req: LeafRequest) -> Result<usize> {
        match req {
            LeafRequest::Leaf(LeafId::Number(h)) | LeafRequest::Header(BlockId::Number(h)) => Ok(h),
            LeafRequest::Leaf(LeafId::Hash(h)) => self
                .leaf_hashes
                .get(&h)
                .copied()
                .context(format!("missing leaf {h}")),
            LeafRequest::Header(BlockId::Hash(h)) => self
                .block_hashes
                .get(&h)
                .copied()
                .context(format!("missing block {h}")),
            LeafRequest::Header(BlockId::PayloadHash(h)) => self
                .payload_hashes
                .get(&h)
                .copied()
                .context(format!("missing payload {h}")),
        }
    }

    /// Prove the header at `height` under the leaf at `root`. Both leaves must exist.
    fn header_proof(&self, root: usize, height: usize) -> HeaderProof {
        let path = self.merkle_trees[root].lookup(height as u64);
        let header = self.leaves[height].header().clone();
        HeaderProof::new(header, path.expect_ok().unwrap().1)
    }

    fn vid_common(&mut self, height: u64, epoch_height: u64) -> VidCommon {
        let epoch = epoch_from_block_number(height, epoch_height);
        let quorum = self.quorum_for_epoch(epoch);
        VidCommon::V1(init_avidm_param(quorum.len()).unwrap())
    }
}

impl TestClient {
    pub fn with_epoch_height(epoch_height: u64) -> Self {
        Self {
            inner: Default::default(),
            epoch_height,
        }
    }

    /// Another server with the same chain so far, which can be told to behave differently.
    pub async fn fork(&self) -> Self {
        Self {
            inner: Arc::new(Mutex::new(self.inner.lock().await.clone())),
            epoch_height: self.epoch_height,
        }
    }

    pub async fn add_view_gap_after(&self, height: usize) {
        self.inner.lock().await.view_gaps.insert(height);
    }

    pub async fn corrupt_next_epoch_qc(&self) {
        self.inner.lock().await.corrupt_next_epoch_qc = true;
    }

    /// Upgrade leaves at `height` and above to `target`. Must be set before those leaves are
    /// generated.
    pub async fn set_upgrade(&self, height: u64, target: Version) {
        self.inner.lock().await.upgrade = Some((height, target));
    }

    pub async fn genesis(&self) -> Genesis {
        let mut inner = self.inner.lock().await;
        Genesis {
            epoch_height: self.epoch_height,
            stake_table: inner
                .quorum_for_epoch(1)
                .iter()
                .map(|(_, validator)| StakeTableEntry {
                    stake_key: validator.stake_table_key.unwrap().into(),
                    stake_amount: validator.stake,
                })
                .collect(),
            first_epoch_with_dynamic_stake_table: EpochNumber::new(
                inner.first_epoch_with_dynamic_stake_table,
            ),
            chain_id: NodeState::mock_v3().chain_config.chain_id,
        }
    }

    pub async fn add_block(&self, height: usize, transactions: Vec<Transaction>) {
        let mut inner = self.inner.lock().await;
        assert!(
            inner.leaves.len() <= height,
            "cannot add transactions for a block which has already been generated"
        );
        inner
            .leaf(height, self.epoch_height, Some(transactions))
            .await;
    }

    pub async fn leaf(&self, height: usize) -> LeafQueryData<SeqTypes> {
        let mut inner = self.inner.lock().await;
        inner.leaf(height, self.epoch_height, None).await
    }

    pub async fn payload(&self, height: usize) -> Payload {
        let mut inner = self.inner.lock().await;
        inner.leaf(height, self.epoch_height, None).await;
        inner.payloads[height].clone()
    }

    pub async fn return_invalid_payload(&self, for_height: usize) {
        let mut inner = self.inner.lock().await;
        inner.invalid_payloads.insert(for_height);
    }

    pub async fn remember_leaf(&self, height: usize) -> LeafQueryData<SeqTypes> {
        let mut inner = self.inner.lock().await;
        inner.missing_leaves.remove(&height);
        inner.invalid_proofs.remove(&height);
        inner.swapped_leaves.remove(&height);
        inner.leaf(height, self.epoch_height, None).await
    }

    pub async fn forget_leaf(&self, height: usize) -> LeafQueryData<SeqTypes> {
        let mut inner = self.inner.lock().await;
        inner.missing_leaves.insert(height);
        inner.leaf(height, self.epoch_height, None).await
    }

    pub async fn omit_namespace_proofs(&self, for_height: usize) {
        let mut inner = self.inner.lock().await;
        inner.omitted_namespace_proofs.insert(for_height);
    }

    pub async fn return_invalid_proof(&self, for_height: usize) {
        let mut inner = self.inner.lock().await;
        inner.invalid_proofs.insert(for_height);
    }

    pub async fn return_wrong_leaf(&self, for_height: usize, substitute: usize) {
        let mut inner = self.inner.lock().await;
        inner.swapped_leaves.insert(for_height, substitute);
    }

    pub async fn quorum_for_epoch(&self, epoch: EpochNumber) -> Vec<StakeTableEntry<PubKey>> {
        let mut inner = self.inner.lock().await;
        inner
            .quorum_for_epoch(*epoch)
            .iter()
            .map(|(_, validator)| StakeTableEntry {
                stake_key: validator.stake_table_key.unwrap().into(),
                stake_amount: validator.stake,
            })
            .collect()
    }

    pub async fn remember_quorum(&self, epoch: EpochNumber) {
        let mut inner = self.inner.lock().await;
        inner.missing_quorums.remove(&*epoch);
    }

    pub async fn forget_quorum(&self, epoch: EpochNumber) {
        let mut inner = self.inner.lock().await;
        inner.missing_quorums.insert(*epoch);
    }

    pub async fn return_invalid_quorum(&self, epoch: EpochNumber) {
        let mut inner = self.inner.lock().await;
        inner.invalid_quorums.insert(*epoch);
    }

    pub async fn vid_common(&self, height: u64) -> VidCommon {
        let mut inner = self.inner.lock().await;
        inner.vid_common(height, self.epoch_height)
    }

    pub async fn mock_block_height(&self, height: u64) {
        let mut inner = self.inner.lock().await;
        inner.mock_block_height = Some(height);
    }

    /// Fail leaf proof requests whose `finalized` hint is more than `max_distance` past the
    /// requested leaf.
    pub async fn reject_distant_finalized_hints(&self, max_distance: u64) {
        let mut inner = self.inner.lock().await;
        inner.max_finalized_hint_distance = Some(max_distance);
    }

    /// Prove every leaf by signatures, like a malicious server that has old keys but cannot connect
    /// its leaves to the one the client trusts.
    pub async fn ignore_finalized_hints(&self) {
        self.inner.lock().await.ignore_finalized_hints = true;
    }

    /// Fail leaf ranges requests, like a server that predates the endpoint.
    pub async fn fail_leaf_ranges(&self) {
        let mut inner = self.inner.lock().await;
        inner.fail_leaf_ranges = true;
    }

    /// Fail payload proof ranges requests, like a server that predates the endpoint.
    pub async fn fail_payload_proof_ranges(&self) {
        let mut inner = self.inner.lock().await;
        inner.fail_payload_proof_ranges = true;
    }

    /// Fail header proofs, like a server that pruned the root's merklized state.
    pub async fn fail_header_proofs(&self) {
        let mut inner = self.inner.lock().await;
        inner.fail_header_proofs = true;
    }

    /// How many header proofs this server was asked for.
    pub async fn header_proof_requests(&self) -> usize {
        self.inner.lock().await.header_proof_requests
    }

    /// Replace the header at `height`, and sign it and the leaves above it through `last` again.
    ///
    /// The headers above `height` stay the same. Before 0.8 nothing in them tells the two chains
    /// apart, except the block Merkle root.
    pub async fn forge_header(&self, height: usize, last: usize) {
        self.forge(height, last, |proposal| {
            *proposal.block_header.l1_head_mut() += 1;
        })
        .await;
    }

    /// Like [`forge_header`](Self::forge_header), but replace a field of the leaf that its header does
    /// not have.
    pub async fn forge_leaf(&self, height: usize, last: usize) {
        self.forge(height, last, |proposal| {
            proposal.next_drb_result = Some([1; 32]);
        })
        .await;
    }

    async fn forge(
        &self,
        height: usize,
        last: usize,
        change: impl Fn(&mut QuorumProposal2<SeqTypes>),
    ) {
        let mut inner = self.inner.lock().await;
        inner.leaf(last, self.epoch_height, None).await;
        for i in height..=last {
            let leaf = inner.leaves[i].leaf();
            let epoch = EpochNumber::new(epoch_from_block_number(i as u64, self.epoch_height));
            let mut proposal = QuorumProposal2 {
                epoch: Some(epoch),
                block_header: leaf.block_header().clone(),
                view_number: leaf.view_number(),
                justify_qc: inner.leaves[i - 1].qc().clone(),
                upgrade_certificate: None,
                view_change_evidence: None,
                next_drb_result: None,
                next_epoch_justify_qc: None,
                state_cert: None,
            };
            if i == height {
                change(&mut proposal);
            }
            let leaf = Leaf2::from_quorum_proposal(&QuorumProposalWrapper { proposal });
            let qc = inner.sign_leaf(&leaf, epoch, self.epoch_height);
            inner.leaves[i] = LeafQueryData::new(leaf, qc).unwrap();
        }
    }

    /// Serve `Certificate2`s from `cert2`, like a server that stores them. Off by default.
    pub async fn serve_cert2s(&self) {
        self.inner.lock().await.serve_cert2s = true;
    }

    /// Have validators register a network key and address. Call it before anything asks
    /// for a quorum.
    pub async fn register_network_info(&self) {
        self.inner.lock().await.network_info = true;
    }

    /// Have validators register an SLH-DSA key, and sign with it in each epoch whose stake table is
    /// selected at 0.8. Call it before anything asks for a quorum.
    pub async fn sign_with_slh_dsa(&self) {
        self.inner.lock().await.slh_dsa = true;
    }

    /// Serve the registrations of `epoch` in reverse order.
    ///
    /// Only the first epoch with a dynamic stake table has more than one registration, so
    /// only for it does this change anything. The stake table hash covers no order, so the
    /// reordered events still match it.
    pub async fn reorder_registrations(&self, epoch: EpochNumber) {
        self.inner
            .lock()
            .await
            .reordered_registrations
            .insert(*epoch);
    }

    /// Serve the registrations of `epoch` in their order again.
    pub async fn restore_registration_order(&self, epoch: EpochNumber) {
        self.inner
            .lock()
            .await
            .reordered_registrations
            .remove(&*epoch);
    }

    /// Drop the `Certificate2` finalizing the leaf at `height`, like a server that never stored it.
    pub async fn forget_cert2(&self, height: usize) {
        let mut inner = self.inner.lock().await;
        inner.leaf(height, self.epoch_height, None).await;
        inner.cert2s.remove(&height);
    }

    /// Replace the `Certificate2` finalizing the leaf at `height` with one that claims `epoch`
    /// and is validly signed by that epoch's quorum.
    pub async fn sign_cert2_with_epoch(&self, height: usize, epoch: EpochNumber) {
        let mut inner = self.inner.lock().await;
        inner.leaf(height, self.epoch_height, None).await;
        let cert2 = inner.cert2s[&height].clone();
        let data = Vote2Data {
            epoch,
            ..cert2.data
        };
        let cert2 = inner.sign_cert2(data, cert2.view_number, self.epoch_height);
        inner.cert2s.insert(height, cert2);
    }

    /// Add a `Certificate2` finalizing the leaf at `height`, signed by its epoch's quorum, even
    /// where the leaf's version is below `NEW_PROTOCOL_VERSION` and no honest node signs one.
    pub async fn sign_cert2_for_leaf(&self, height: usize) {
        let mut inner = self.inner.lock().await;
        inner.leaf(height, self.epoch_height, None).await;
        let leaf = inner.leaves[height].leaf().clone();
        let data = Vote2Data {
            leaf_commit: leaf.commit(),
            epoch: EpochNumber::new(epoch_from_block_number(height as u64, self.epoch_height)),
            block_number: height as u64,
        };
        let cert2 = inner.sign_cert2(data, leaf.view_number(), self.epoch_height);
        inner.cert2s.insert(height, cert2);
    }
}

impl Client for TestClient {
    type Server = Self;

    fn get_verified<'a, R, T, F, V>(
        &'a self,
        get: impl Fn(&'a Self) -> F + Send + 'a,
        verify: impl Fn(R) -> V + Send + Sync + 'a,
    ) -> BoxFuture<'a, Result<T>>
    where
        R: Send + 'a,
        T: Send + 'a,
        F: Future<Output = Result<R>> + Send + 'a,
        V: Future<Output = Result<T>> + Send + 'a,
    {
        async move { verify(get(self).await?).await }.boxed()
    }

    async fn block_height(&self) -> Result<u64> {
        let inner = self.inner.lock().await;
        Ok(inner
            .mock_block_height
            .unwrap_or_else(|| inner.leaves.len() as u64))
    }

    async fn leaf_proof(
        &self,
        id: impl Into<LeafRequest> + Send,
        finalized: Option<u64>,
    ) -> Result<LeafProof> {
        let mut inner = self.inner.lock().await;

        let mut height = inner.leaf_height(id.into())?;
        ensure!(
            !inner.missing_leaves.contains(&height),
            "missing leaf {height}"
        );
        if inner.invalid_proofs.contains(&height) {
            tracing::info!(height, "return mock incorrect proof");
            return Ok(LeafProof::default());
        }
        if let Some(sub) = inner.swapped_leaves.get(&height) {
            tracing::info!(height, sub, "return wrong leaf");
            height = *sub;
        };

        if let (Some(finalized), Some(max_distance)) =
            (finalized, inner.max_finalized_hint_distance)
            && finalized.saturating_sub(height as u64) > max_distance
        {
            bail!(
                "finalized hint ({finalized}) is more than {max_distance} blocks past the \
                 requested leaf ({height})"
            );
        }

        let leaf = inner.leaf(height, self.epoch_height, None).await;

        let mut proof = LeafProof::default();
        proof.push(leaf.clone());
        // A client that looks up a leaf by hash may name a finalized leaf that is not above it.
        let finalized = finalized
            .map(|finalized| finalized as usize)
            .filter(|&finalized| finalized > height && !inner.ignore_finalized_hints);
        if let Some(finalized) = finalized {
            let child = inner.leaf(height + 1, self.epoch_height, None).await;
            if finalized == height + 1 {
                return Ok(proof);
            }
            if child.header().parent_leaf_commitment().is_some() {
                // As in production, a chain of leaves replaces a header proof that is not there.
                if inner.fail_header_proofs {
                    for next in height + 1..finalized {
                        proof.push(inner.leaf(next, self.epoch_height, None).await);
                    }
                } else {
                    let child = inner.header_proof(finalized, height + 1);
                    proof.add_inclusion(child, leaf.qc().clone(), None);
                }
                return Ok(proof);
            }
            if finalized == height + 2 {
                tracing::info!(
                    height,
                    finalized,
                    "path to finalized is shorter than path to QC-chain, using finalized"
                );
                proof.push(child);
                return Ok(proof);
            }
        }

        // For new-protocol leaves, finality is a single `Certificate2` rather than a QC chain.
        if leaf.leaf().block_header().version() >= NEW_PROTOCOL_VERSION {
            let cert2 = inner
                .cert2s
                .get(&height)
                .with_context(|| format!("missing cert2 for new-protocol leaf {height}"))?
                .clone();
            proof.add_certificate(Arc::new(cert2), leaf.qc().clone());
            return Ok(proof);
        }

        const MAX_PROOF_LEAVES: usize = 16;
        let mut next = height + 1;
        loop {
            let leaf = inner.leaf(next, self.epoch_height, None).await;
            next += 1;
            if proof.push(leaf) {
                break;
            }
            ensure!(
                next < height + MAX_PROOF_LEAVES,
                "could not assemble finality proof for leaf {height} within {MAX_PROOF_LEAVES} \
                 leaves; add a higher bound or fewer view gaps"
            );
        }

        Ok(proof)
    }

    async fn header_proof(&self, root: u64, id: BlockId<SeqTypes>) -> Result<HeaderProof> {
        let mut inner = self.inner.lock().await;
        inner.header_proof_requests += 1;
        ensure!(
            !inner.fail_header_proofs,
            "no merklized state at root {root}"
        );

        let root = root as usize;
        let mut height = inner.leaf_height(id.into())?;
        ensure!(
            !inner.missing_leaves.contains(&height),
            "missing leaf {height}"
        );
        if inner.invalid_proofs.contains(&height) {
            tracing::info!(root, height, "return mock invalid proof");
            let leaf = inner.leaf(height, self.epoch_height, None).await;
            // Construct a proof using a Merkle tree of the wrong height.
            let mt = BlockMerkleTree::from_elems(
                Some(BLOCK_MERKLE_TREE_HEIGHT + 1),
                [leaf.block_hash()],
            )
            .unwrap();
            let proof = mt.lookup(0).expect_ok().unwrap().1;
            return Ok(HeaderProof::new(leaf.header().clone(), proof));
        }
        if let Some(sub) = inner.swapped_leaves.get(&height) {
            tracing::info!(height, sub, "return wrong leaf");
            height = *sub;
        };

        ensure!(height < root);

        tracing::info!(height, root, "get proof from Merkle tree");
        Ok(inner.header_proof(root, height))
    }

    async fn get_leaves_in_range(
        &self,
        start_height: usize,
        end_height: usize,
    ) -> Result<Vec<LeafQueryData<SeqTypes>>> {
        let mut leaves = Vec::new();
        let mut inner = self.inner.lock().await;
        for h in start_height..end_height {
            let height = *inner.swapped_leaves.get(&h).unwrap_or(&h);
            leaves.push(inner.leaf(height, self.epoch_height, None).await);
        }
        Ok(leaves)
    }

    async fn get_leaves_for_ranges(
        &self,
        ranges: &[Range<u64>],
    ) -> Result<Vec<LeafQueryData<SeqTypes>>> {
        let mut leaves = Vec::new();
        let mut inner = self.inner.lock().await;
        ensure!(
            !inner.fail_leaf_ranges,
            "leaf ranges endpoint not supported"
        );
        for height in ranges.iter().flat_map(|range| range.clone()) {
            let height = *inner
                .swapped_leaves
                .get(&(height as usize))
                .unwrap_or(&(height as usize));
            leaves.push(inner.leaf(height, self.epoch_height, None).await);
        }
        Ok(leaves)
    }

    async fn stake_table_events(&self, epoch: EpochNumber) -> Result<Vec<StakeTableEvent>> {
        let mut inner = self.inner.lock().await;

        ensure!(
            !inner.missing_quorums.contains(&*epoch),
            "missing quorum for epoch {epoch}"
        );

        if inner.invalid_quorums.contains(&*epoch) {
            // Return random events to create an invalid stake table.
            let mut events = vec![];
            let mut seed = [0; 32];
            rand::thread_rng().fill_bytes(&mut seed);
            register_validator_events(&mut events, &random_validator());
            return Ok(events);
        }

        let mut events = vec![];
        if *epoch == inner.first_epoch_with_dynamic_stake_table {
            // Generate events such that the first dynamic stake table is the same as the static
            // stake table we started with.
            let reorder = inner.reordered_registrations.contains(&*epoch);
            let mut validators: Vec<_> = inner
                .quorum_for_epoch(*epoch)
                .iter()
                .map(|(_, validator)| validator.clone())
                .collect();
            if reorder {
                validators.reverse();
            }
            for validator in &validators {
                register_validator_events(&mut events, validator);
                events.extend(inner.slh_dsa_registration(validator));
            }
        } else if *epoch > inner.first_epoch_with_dynamic_stake_table {
            // For each subsequent epoch, just generate one event for the new validator which joined
            // in that epoch.
            let (_, validator) = inner.quorum_for_epoch(*epoch)[(*epoch as usize) - 1].clone();
            register_validator_events(&mut events, &validator);
            events.extend(inner.slh_dsa_registration(&validator));
        }
        Ok(events)
    }

    async fn payload_proof(&self, height: u64) -> Result<PayloadProof> {
        let mut inner = self.inner.lock().await;

        let vid_common = inner.vid_common(height, self.epoch_height);
        let height = height as usize;
        ensure!(height < inner.payloads.len());

        let payload = if inner.invalid_payloads.contains(&height) {
            tracing::info!(height, "return mock incorrect payload proof");
            // Keep the honest namespace table, so the proof is rejected for its commitment and
            // not for the table, which is checked first.
            let honest = &inner.payloads[height];
            let mut bytes = honest.raw_payload().to_vec();
            bytes.push(0);
            Payload::from_bytes(&bytes, honest.ns_table())
        } else {
            inner.payloads[height].clone()
        };

        Ok(PayloadProof::new(payload, vid_common))
    }

    async fn payload_proofs_in_range(&self, start: u64, end: u64) -> Result<Vec<PayloadProof>> {
        let mut proofs = vec![];
        for i in start..end {
            proofs.push(self.payload_proof(i).await?);
        }
        Ok(proofs)
    }

    async fn payload_proofs_for_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<PayloadProof>> {
        ensure!(
            !self.inner.lock().await.fail_payload_proof_ranges,
            "payload proof ranges endpoint not supported"
        );
        let mut proofs = vec![];
        for height in ranges.iter().flat_map(|range| range.clone()) {
            proofs.push(self.payload_proof(height).await?);
        }
        Ok(proofs)
    }

    async fn namespace_proof(
        &self,
        height: u64,
        mut namespace: NamespaceId,
    ) -> Result<NamespaceProof> {
        let mut inner = self.inner.lock().await;

        let vid_common = inner.vid_common(height, self.epoch_height);
        let height = height as usize;
        ensure!(height < inner.payloads.len());

        let (payload, ns_table) = if inner.invalid_payloads.contains(&height) {
            // To mock an invalid proof, we use a different payload which doesn't match the actual
            // payload for the requested block.
            tracing::info!(height, "return mock incorrect namespace proof");
            let mut payload = vec![0; 32];
            rand::thread_rng().fill_bytes(&mut payload);
            let tx = Transaction::new(namespace, payload);
            let node_state = NodeState::mock_v3();
            Payload::from_transactions_sync(&[tx], node_state.chain_config).unwrap()
        } else {
            (
                inner.payloads[height].clone(),
                inner.leaves[height].header().ns_table().clone(),
            )
        };

        if inner.invalid_proofs.contains(&height) {
            // If we are returning a mock invalid proof, return a proof for the wrong namespace so
            // that verification will fail.
            namespace = NamespaceId::from(u64::from(namespace) + 1);
        }

        let Some(ns_index) = ns_table.find_ns_id(&namespace) else {
            return Ok(NamespaceProof::not_present());
        };
        let proof = NsProof::new(&payload, &ns_index, &vid_common)
            .context("failed to construct NsProof")?;
        Ok(NamespaceProof::new(proof, vid_common))
    }

    async fn namespace_proofs_in_range(
        &self,
        start: u64,
        end: u64,
        namespace: NamespaceId,
    ) -> Result<Vec<NamespaceProof>> {
        let mut proofs = vec![];
        for i in start..end {
            proofs.push(self.namespace_proof(i, namespace).await?);
        }
        Ok(proofs)
    }

    async fn namespaces_proofs_in_range(
        &self,
        start: u64,
        end: u64,
        namespaces: &[NamespaceId],
    ) -> Result<Vec<HashMap<NamespaceId, NamespaceProof>>> {
        let mut proofs = vec![];
        for i in start..end {
            // Mirror the server: only include namespaces actually present in the block.
            let present: Vec<_> = {
                let inner = self.inner.lock().await;
                if inner.omitted_namespace_proofs.contains(&(i as usize)) {
                    proofs.push(HashMap::new());
                    continue;
                }
                let ns_table = inner.leaves[i as usize].header().ns_table().clone();
                namespaces
                    .iter()
                    .copied()
                    .filter(|ns| ns_table.find_ns_id(ns).is_some())
                    .collect()
            };
            let mut block_proofs = HashMap::new();
            for ns in present {
                block_proofs.insert(ns, self.namespace_proof(i, ns).await?);
            }
            proofs.push(block_proofs);
        }
        Ok(proofs)
    }

    async fn cert2(&self, height: u64) -> Result<Option<Certificate2<SeqTypes>>> {
        let mut inner = self.inner.lock().await;
        if !inner.serve_cert2s {
            return Ok(None);
        }
        inner.leaf(height as usize, self.epoch_height, None).await;
        Ok(inner.cert2s.get(&(height as usize)).cloned())
    }
}

/// The events that register `validator`, delegate its stake and set its network keys.
pub fn register_validator_events(
    events: &mut Vec<StakeTableEvent>,
    validator: &AuthenticatedValidator<BLSPubKey>,
) {
    events.push(StakeTableEvent::Register(ValidatorRegistered {
        account: validator.account,
        blsVk: validator.stake_table_key.unwrap().into(),
        schnorrVk: validator.state_ver_key().clone().into(),
        commission: validator.commission,
    }));
    for (&delegator, &amount) in &validator.delegators {
        events.push(StakeTableEvent::Delegate(Delegated {
            delegator,
            validator: validator.account,
            amount,
        }));
    }
    if let Some(key) = validator.x25519_key {
        events.push(StakeTableEvent::X25519KeyUpdate(X25519KeyUpdated {
            validator: validator.account,
            x25519Key: key.as_bytes().into(),
        }));
    }
    if let Some(addr) = &validator.p2p_addr {
        events.push(StakeTableEvent::P2pAddrUpdate(P2pAddrUpdated {
            validator: validator.account,
            p2pAddr: addr.to_string(),
        }));
    }
}

pub fn random_validator() -> AuthenticatedValidator<BLSPubKey> {
    let account = Address::random();
    let mut seed = [0; 32];
    rand::thread_rng().fill_bytes(&mut seed);
    let stake = U256::from(rand::thread_rng().next_u64());
    RegisteredValidator {
        account,
        stake_table_key: Some(BLSPubKey::generated_from_seed_indexed(seed, 0).0),
        state_ver_key: Some(SchnorrPubKey::generated_from_seed_indexed(seed, 0).0),
        stake,
        commission: 1,
        delegators: [(Address::random(), stake)].into_iter().collect(),
        authenticated: true,
        x25519_key: None,
        p2p_addr: None,
        slh_dsa_key: None,
    }
    .try_into()
    .expect("authenticated validator")
}
