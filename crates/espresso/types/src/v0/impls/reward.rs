use std::{borrow::Borrow, collections::HashSet, iter::once, str::FromStr, sync::Arc};

use alloy::primitives::{
    Address, B256, U256,
    utils::{ParseUnits, parse_units},
};
use anyhow::{Context, bail, ensure};
use ark_serialize::{
    CanonicalDeserialize, CanonicalSerialize, Compress, Read, SerializationError, Valid, Validate,
};
use espresso_utils::{
    impl_serde_from_string_or_integer, impl_to_fixed_bytes, ser::FromStringOrInteger,
};
use hotshot_contract_adapter::reward::RewardProofSiblings;
use hotshot_types::{
    data::{EpochNumber, ViewNumber},
    epoch_membership::EpochMembershipCoordinator,
    signature_key::BLSPubKey,
    traits::election::{Membership, MembershipSnapshot},
    utils::epoch_from_block_number,
};
use jf_merkle_tree_compat::{
    ForgetableMerkleTreeScheme, ForgetableUniversalMerkleTreeScheme, LookupResult,
    MerkleTreeScheme, ToTraversalPath, UniversalMerkleTreeScheme, prelude::MerkleNode,
};
use num_traits::CheckedSub;
use tokio::task::JoinHandle;
use vbs::version::Version;
use versions::{DRB_AND_HEADER_UPGRADE_VERSION, EPOCH_REWARD_VERSION, EPOCH_VERSION};

use super::{
    Leaf2, NodeState, ValidatedState,
    fee_info::{is_lookup_shaped, is_tree_lookup_shaped},
    v0_3::{AuthenticatedValidator, COMMISSION_BASIS_POINTS, RewardAmount},
    v0_4::{
        RewardAccountProofV2, RewardAccountQueryDataV2, RewardAccountV2, RewardMerkleCommitmentV2,
        RewardMerkleProofV2, RewardMerkleTreeV2, forgotten_accounts_include,
    },
};
use crate::{
    EpochSnapshot, FeeAccount, PubKey, SeqTypes,
    eth_signature_key::EthKeyPair,
    v0_3::{
        REWARD_MERKLE_TREE_V1_HEIGHT, RewardAccountProofV1, RewardAccountV1,
        RewardMerkleCommitmentV1, RewardMerkleProofV1, RewardMerkleTreeV1,
    },
    v0_4::{Delta, REWARD_MERKLE_TREE_V2_ARITY, REWARD_MERKLE_TREE_V2_HEIGHT},
    v0_5::LeaderCounts,
};

impl_serde_from_string_or_integer!(RewardAmount);
impl_to_fixed_bytes!(RewardAmount, U256);

impl From<u64> for RewardAmount {
    fn from(amt: u64) -> Self {
        Self(U256::from(amt))
    }
}

impl CheckedSub for RewardAmount {
    fn checked_sub(&self, v: &Self) -> Option<Self> {
        self.0.checked_sub(v.0).map(RewardAmount)
    }
}

impl FromStr for RewardAmount {
    type Err = <U256 as FromStr>::Err;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(s.parse()?))
    }
}

impl FromStringOrInteger for RewardAmount {
    type Binary = U256;
    type Integer = u64;

    fn from_binary(b: Self::Binary) -> anyhow::Result<Self> {
        Ok(Self(b))
    }

    fn from_integer(i: Self::Integer) -> anyhow::Result<Self> {
        Ok(i.into())
    }

    fn from_string(s: String) -> anyhow::Result<Self> {
        // For backwards compatibility, we have an ad hoc parser for WEI amounts
        // represented as hex strings.
        if let Some(s) = s.strip_prefix("0x") {
            return Ok(Self(s.parse()?));
        }

        // Strip an optional non-numeric suffix, which will be interpreted as a unit.
        let (base, unit) = s
            .split_once(char::is_whitespace)
            .unwrap_or((s.as_str(), "wei"));
        match parse_units(base, unit)? {
            ParseUnits::U256(n) => Ok(Self(n)),
            ParseUnits::I256(_) => bail!("amount cannot be negative"),
        }
    }

    fn to_binary(&self) -> anyhow::Result<Self::Binary> {
        Ok(self.0)
    }

    fn to_string(&self) -> anyhow::Result<String> {
        Ok(format!("{self}"))
    }
}

impl RewardAmount {
    pub fn as_u64(&self) -> Option<u64> {
        if self.0 <= U256::from(u64::MAX) {
            Some(self.0.to::<u64>())
        } else {
            None
        }
    }
}

impl From<[u8; 20]> for RewardAccountV1 {
    fn from(bytes: [u8; 20]) -> Self {
        Self(Address::from(bytes))
    }
}

impl AsRef<[u8]> for RewardAccountV1 {
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl<const ARITY: usize> ToTraversalPath<ARITY> for RewardAccountV1 {
    fn to_traversal_path(&self, height: usize) -> Vec<usize> {
        self.0
            .as_slice()
            .iter()
            .take(height)
            .map(|i| *i as usize)
            .collect()
    }
}

impl RewardAccountV2 {
    /// Return inner `Address`
    pub fn address(&self) -> Address {
        self.0
    }
    /// Return byte slice representation of inner `Address` type
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }
    /// Return array containing underlying bytes of inner `Address` type
    pub fn to_fixed_bytes(self) -> [u8; 20] {
        self.0.into_array()
    }
    pub fn test_key_pair() -> EthKeyPair {
        EthKeyPair::from_mnemonic(
            "test test test test test test test test test test test junk",
            0u32,
        )
        .unwrap()
    }
}

impl RewardAccountV1 {
    /// Return inner `Address`
    pub fn address(&self) -> Address {
        self.0
    }
    /// Return byte slice representation of inner `Address` type
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }
    /// Return array containing underlying bytes of inner `Address` type
    pub fn to_fixed_bytes(self) -> [u8; 20] {
        self.0.into_array()
    }
    pub fn test_key_pair() -> EthKeyPair {
        EthKeyPair::from_mnemonic(
            "test test test test test test test test test test test junk",
            0u32,
        )
        .unwrap()
    }
}

impl FromStr for RewardAccountV2 {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(s.parse()?))
    }
}

impl FromStr for RewardAccountV1 {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(s.parse()?))
    }
}

impl Valid for RewardAmount {
    fn check(&self) -> Result<(), SerializationError> {
        Ok(())
    }
}

impl Valid for RewardAccountV2 {
    fn check(&self) -> Result<(), SerializationError> {
        Ok(())
    }
}

impl Valid for RewardAccountV1 {
    fn check(&self) -> Result<(), SerializationError> {
        Ok(())
    }
}

impl CanonicalSerialize for RewardAmount {
    fn serialize_with_mode<W: std::io::prelude::Write>(
        &self,
        mut writer: W,
        _compress: Compress,
    ) -> Result<(), SerializationError> {
        Ok(writer.write_all(&self.to_fixed_bytes())?)
    }

    fn serialized_size(&self, _compress: Compress) -> usize {
        core::mem::size_of::<U256>()
    }
}
impl CanonicalDeserialize for RewardAmount {
    fn deserialize_with_mode<R: Read>(
        mut reader: R,
        _compress: Compress,
        _validate: Validate,
    ) -> Result<Self, SerializationError> {
        let mut bytes = [0u8; core::mem::size_of::<U256>()];
        reader.read_exact(&mut bytes)?;
        let value = U256::from_le_slice(&bytes);
        Ok(Self(value))
    }
}

impl CanonicalSerialize for RewardAccountV2 {
    fn serialize_with_mode<W: std::io::prelude::Write>(
        &self,
        mut writer: W,
        _compress: Compress,
    ) -> Result<(), SerializationError> {
        Ok(writer.write_all(self.0.as_slice())?)
    }

    fn serialized_size(&self, _compress: Compress) -> usize {
        core::mem::size_of::<Address>()
    }
}
impl CanonicalDeserialize for RewardAccountV2 {
    fn deserialize_with_mode<R: Read>(
        mut reader: R,
        _compress: Compress,
        _validate: Validate,
    ) -> Result<Self, SerializationError> {
        let mut bytes = [0u8; core::mem::size_of::<Address>()];
        reader.read_exact(&mut bytes)?;
        let value = Address::from_slice(&bytes);
        Ok(Self(value))
    }
}

impl CanonicalSerialize for RewardAccountV1 {
    fn serialize_with_mode<W: std::io::prelude::Write>(
        &self,
        mut writer: W,
        _compress: Compress,
    ) -> Result<(), SerializationError> {
        Ok(writer.write_all(self.0.as_slice())?)
    }

    fn serialized_size(&self, _compress: Compress) -> usize {
        core::mem::size_of::<Address>()
    }
}
impl CanonicalDeserialize for RewardAccountV1 {
    fn deserialize_with_mode<R: Read>(
        mut reader: R,
        _compress: Compress,
        _validate: Validate,
    ) -> Result<Self, SerializationError> {
        let mut bytes = [0u8; core::mem::size_of::<Address>()];
        reader.read_exact(&mut bytes)?;
        let value = Address::from_slice(&bytes);
        Ok(Self(value))
    }
}

impl From<[u8; 20]> for RewardAccountV2 {
    fn from(bytes: [u8; 20]) -> Self {
        Self(Address::from(bytes))
    }
}

impl AsRef<[u8]> for RewardAccountV2 {
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl<const ARITY: usize> ToTraversalPath<ARITY> for RewardAccountV2 {
    fn to_traversal_path(&self, height: usize) -> Vec<usize> {
        let mut result = vec![0; height];

        // Convert 20-byte address to U256
        let mut value = U256::from_be_slice(self.0.as_slice());

        // Extract digits using modulo and division (LSB first)
        for item in result.iter_mut().take(height) {
            let digit = (value % U256::from(ARITY)).to::<usize>();
            *item = digit;
            value /= U256::from(ARITY);
        }

        result
    }
}

impl RewardAccountProofV2 {
    pub fn presence(
        pos: FeeAccount,
        proof: <RewardMerkleTreeV2 as MerkleTreeScheme>::MembershipProof,
    ) -> Self {
        Self {
            account: pos.into(),
            proof: RewardMerkleProofV2::Presence(proof),
        }
    }

    pub fn absence(
        pos: RewardAccountV2,
        proof: <RewardMerkleTreeV2 as UniversalMerkleTreeScheme>::NonMembershipProof,
    ) -> Self {
        Self {
            account: pos.into(),
            proof: RewardMerkleProofV2::Absence(proof),
        }
    }

    pub fn prove(tree: &RewardMerkleTreeV2, account: Address) -> Option<(Self, U256)> {
        match tree.universal_lookup(RewardAccountV2(account)) {
            LookupResult::Ok(balance, proof) => Some((
                Self {
                    account,
                    proof: RewardMerkleProofV2::Presence(proof),
                },
                balance.0,
            )),
            LookupResult::NotFound(proof) => Some((
                Self {
                    account,
                    proof: RewardMerkleProofV2::Absence(proof),
                },
                U256::ZERO,
            )),
            LookupResult::NotInMemory => None,
        }
    }

    pub fn verify(&self, comm: &RewardMerkleCommitmentV2) -> anyhow::Result<U256> {
        match &self.proof {
            RewardMerkleProofV2::Presence(proof) => {
                ensure!(
                    RewardMerkleTreeV2::verify(comm, RewardAccountV2(self.account), proof)?.is_ok(),
                    "invalid proof"
                );
                Ok(proof
                    .elem()
                    .context("presence proof is missing account balance")?
                    .0)
            },
            RewardMerkleProofV2::Absence(proof) => {
                let tree = RewardMerkleTreeV2::from_commitment(comm);
                ensure!(
                    RewardMerkleTreeV2::non_membership_verify(
                        tree.commitment(),
                        RewardAccountV2(self.account),
                        proof
                    )?,
                    "invalid proof"
                );
                Ok(U256::ZERO)
            },
        }
    }

    pub fn remember(&self, tree: &mut RewardMerkleTreeV2) -> anyhow::Result<()> {
        match &self.proof {
            RewardMerkleProofV2::Presence(proof) => {
                tree.remember(
                    RewardAccountV2(self.account),
                    proof
                        .elem()
                        .context("presence proof is missing account balance")?,
                    proof,
                )?;
                Ok(())
            },
            RewardMerkleProofV2::Absence(proof) => {
                tree.non_membership_remember(RewardAccountV2(self.account), proof)?;
                Ok(())
            },
        }
    }
}

impl TryInto<RewardProofSiblings> for RewardAccountProofV2 {
    type Error = anyhow::Error;

    /// Generate a Solidity-compatible proof for this account
    ///
    /// The proof is returned without leaf value. The caller is expected to
    /// obtain the leaf value from the jellyfish proof (Self).
    fn try_into(self) -> anyhow::Result<RewardProofSiblings> {
        // NOTE: rustfmt fails to format this file if the nesting is too deep.
        let proof = if let RewardMerkleProofV2::Presence(proof) = &self.proof {
            proof
        } else {
            bail!("only presence proofs supported")
        };

        let path = ToTraversalPath::<{ REWARD_MERKLE_TREE_V2_ARITY }>::to_traversal_path(
            &RewardAccountV2(self.account),
            REWARD_MERKLE_TREE_V2_HEIGHT,
        );

        if path.len() != REWARD_MERKLE_TREE_V2_HEIGHT {
            bail!("Invalid proof: unexpected path length: {}", path.len());
        };

        let siblings: [B256; REWARD_MERKLE_TREE_V2_HEIGHT] = proof
            .proof
            .iter()
            .enumerate()
            .skip(1) // Skip the leaf node (first element)
            .filter_map(|(level_idx, node)| match node {
                MerkleNode::Branch { children, .. } => {
                    // Use the path to determine which sibling we need
                    let path_direction = path.get(level_idx - 1).copied().expect("exists");
                    let sibling_idx = if path_direction == 0 { 1 } else { 0 };
                    if sibling_idx >= children.len() {
                        panic!(
                            "Invalid proof: index={sibling_idx} length={}",
                            children.len()
                        );
                    };

                    match children[sibling_idx].as_ref() {
                        MerkleNode::Empty => Some(B256::ZERO),
                        MerkleNode::Leaf { value, .. } => {
                            let bytes = value.as_ref();
                            Some(B256::from_slice(bytes))
                        },
                        MerkleNode::Branch { value, .. } => {
                            let bytes = value.as_ref();
                            Some(B256::from_slice(bytes))
                        },
                        MerkleNode::ForgettenSubtree { value } => {
                            let bytes = value.as_ref();
                            Some(B256::from_slice(bytes))
                        },
                    }
                },
                _ => None,
            })
            .collect::<Vec<B256>>()
            .try_into()
            .map_err(|err: Vec<_>| {
                panic!(
                    "Invalid proof length: {:?}, this should never happen",
                    err.len()
                )
            })
            .unwrap();

        Ok(siblings.into())
    }
}

impl RewardAccountProofV1 {
    pub fn presence(
        pos: FeeAccount,
        proof: <RewardMerkleTreeV1 as MerkleTreeScheme>::MembershipProof,
    ) -> Self {
        Self {
            account: pos.into(),
            proof: RewardMerkleProofV1::Presence(proof),
        }
    }

    pub fn absence(
        pos: RewardAccountV1,
        proof: <RewardMerkleTreeV1 as UniversalMerkleTreeScheme>::NonMembershipProof,
    ) -> Self {
        Self {
            account: pos.into(),
            proof: RewardMerkleProofV1::Absence(proof),
        }
    }

    /// Returns `None` if `account` is not in memory, or if `tree` does not have the v1 reward
    /// tree's height, as a tree decoded from a peer may not.
    pub fn prove(tree: &RewardMerkleTreeV1, account: Address) -> Option<(Self, U256)> {
        if tree.height() != REWARD_MERKLE_TREE_V1_HEIGHT {
            return None;
        }
        match tree.universal_lookup(RewardAccountV1(account)) {
            LookupResult::Ok(balance, proof) => Some((
                Self {
                    account,
                    proof: RewardMerkleProofV1::Presence(proof),
                },
                balance.0,
            )),
            LookupResult::NotFound(proof) => Some((
                Self {
                    account,
                    proof: RewardMerkleProofV1::Absence(proof),
                },
                U256::ZERO,
            )),
            LookupResult::NotInMemory => None,
        }
    }

    /// A proof that passes remembers into any tree with root `comm`, so a caller can remember
    /// it without handling a failure.
    pub fn verify(&self, comm: &RewardMerkleCommitmentV1) -> anyhow::Result<U256> {
        let (RewardMerkleProofV1::Presence(proof) | RewardMerkleProofV1::Absence(proof)) =
            &self.proof;
        ensure!(is_lookup_shaped(proof), "proof is not shaped like a lookup");
        let balance = match &self.proof {
            RewardMerkleProofV1::Presence(proof) => {
                ensure!(
                    RewardMerkleTreeV1::verify(comm, RewardAccountV1(self.account), proof)?.is_ok(),
                    "invalid proof"
                );
                proof
                    .elem()
                    .context("presence proof is missing account balance")?
                    .0
            },
            RewardMerkleProofV1::Absence(proof) => {
                let tree = RewardMerkleTreeV1::from_commitment(comm);
                ensure!(
                    RewardMerkleTreeV1::non_membership_verify(
                        tree.commitment(),
                        RewardAccountV1(self.account),
                        proof
                    )?,
                    "invalid proof"
                );
                U256::ZERO
            },
        };
        // `MerkleTreeScheme::verify` recomputes each node on the path and ignores the value the
        // proof stores for it, which `remember` compares. A tree holding only the root adopts the
        // most proof nodes, so it is the strictest target.
        self.remember(&mut RewardMerkleTreeV1::from_commitment(comm))
            .context("proof cannot be remembered")?;
        Ok(balance)
    }

    /// Prove each of `accounts` out of `snapshot`, a partial tree from an untrusted peer, and
    /// verify every proof against `root`. Fails if the snapshot's height is not the tree height,
    /// the snapshot lacks an account, or any proof does not verify.
    pub fn verify_snapshot(
        snapshot: &RewardMerkleTreeV1,
        accounts: &[RewardAccountV1],
        root: &RewardMerkleCommitmentV1,
    ) -> anyhow::Result<Vec<Self>> {
        ensure!(
            snapshot.height() == REWARD_MERKLE_TREE_V1_HEIGHT,
            "snapshot has height {}, expected {REWARD_MERKLE_TREE_V1_HEIGHT}",
            snapshot.height()
        );
        ensure!(
            is_tree_lookup_shaped(snapshot)?,
            "snapshot is not shaped like a merkle tree"
        );
        accounts
            .iter()
            .map(|account| {
                let (proof, _) = Self::prove(snapshot, account.0)
                    .with_context(|| format!("response missing v1 reward account {account}"))?;
                proof.verify(root).with_context(|| {
                    format!("invalid proof for v1 reward account {account}, root: {root}")
                })?;
                Ok(proof)
            })
            .collect()
    }

    pub fn remember(&self, tree: &mut RewardMerkleTreeV1) -> anyhow::Result<()> {
        match &self.proof {
            RewardMerkleProofV1::Presence(proof) => {
                tree.remember(
                    RewardAccountV1(self.account),
                    proof
                        .elem()
                        .context("presence proof is missing account balance")?,
                    proof,
                )?;
                Ok(())
            },
            RewardMerkleProofV1::Absence(proof) => {
                tree.non_membership_remember(RewardAccountV1(self.account), proof)?;
                Ok(())
            },
        }
    }
}

impl From<(RewardAccountProofV2, U256)> for RewardAccountQueryDataV2 {
    fn from((proof, balance): (RewardAccountProofV2, U256)) -> Self {
        Self { balance, proof }
    }
}

#[derive(Clone, Debug)]
pub struct ComputedRewards {
    leader_address: Address,
    // leader commission reward
    leader_commission: RewardAmount,
    // delegator rewards
    delegators: Vec<(Address, RewardAmount)>,
}

impl ComputedRewards {
    pub fn new(
        delegators: Vec<(Address, RewardAmount)>,
        leader_address: Address,
        leader_commission: RewardAmount,
    ) -> Self {
        Self {
            delegators,
            leader_address,
            leader_commission,
        }
    }

    pub fn leader_commission(&self) -> &RewardAmount {
        &self.leader_commission
    }

    pub fn delegators(&self) -> &Vec<(Address, RewardAmount)> {
        &self.delegators
    }

    // chains delegation rewards and leader commission reward
    pub fn all_rewards(self) -> Vec<(Address, RewardAmount)> {
        self.delegators
            .into_iter()
            .chain(once((self.leader_address, self.leader_commission)))
            .collect()
    }
}

/// Maps each validator to its leader count for an epoch.
pub struct ValidatorLeaderCounts(Vec<(AuthenticatedValidator<BLSPubKey>, u16)>);

impl ValidatorLeaderCounts {
    /// Construct from a sorted validator list and the corresponding leader counts array.
    ///
    /// Reads the stake table and validator records from a single
    /// `EpochSnapshot`, so all entries come from one consistent
    /// per-epoch view. Validators whose leader count is zero are
    /// included so that indexing remains consistent.
    pub fn new(snapshot: &EpochSnapshot, leader_counts: LeaderCounts) -> anyhow::Result<Self> {
        let entries: Vec<_> = snapshot
            .stake_table()
            .zip(leader_counts.iter().copied())
            .map(|(entry, count)| {
                let validator = snapshot.validator_config(&entry.stake_table_entry.stake_key)?;
                Ok((validator.clone(), count))
            })
            .collect::<anyhow::Result<_>>()?;

        Ok(Self(entries))
    }

    /// Iterate over all validators that have count greater than 0
    pub fn active_leaders(
        &self,
    ) -> impl Iterator<Item = (&AuthenticatedValidator<BLSPubKey>, u16)> {
        self.0
            .iter()
            .filter(|(_, count)| *count > 0)
            .map(|(v, count)| (v, *count))
    }

    /// All reward accounts (validator + delegators) for validators that led blocks.
    fn all_reward_accounts(&self) -> Vec<RewardAccountV2> {
        self.active_leaders()
            .flat_map(|(v, _)| {
                std::iter::once(RewardAccountV2(v.account))
                    .chain(v.delegators.keys().map(|d| RewardAccountV2(*d)))
            })
            .collect()
    }
}

pub struct RewardDistributor {
    validator: AuthenticatedValidator<BLSPubKey>,
    block_reward: RewardAmount,
    total_distributed: RewardAmount,
}

impl RewardDistributor {
    pub fn new(
        validator: AuthenticatedValidator<BLSPubKey>,
        block_reward: RewardAmount,
        total_distributed: RewardAmount,
    ) -> Self {
        Self {
            validator,
            block_reward,
            total_distributed,
        }
    }

    pub fn validator(&self) -> AuthenticatedValidator<BLSPubKey> {
        self.validator.clone()
    }

    pub fn block_reward(&self) -> RewardAmount {
        self.block_reward
    }

    pub fn total_distributed(&self) -> RewardAmount {
        self.total_distributed
    }

    pub fn update_rewards_delta(&self, delta: &mut Delta) -> anyhow::Result<()> {
        // Update delta rewards
        delta
            .rewards_delta
            .insert(RewardAccountV2(self.validator().account));
        delta.rewards_delta.extend(
            self.validator()
                .delegators
                .keys()
                .map(|d| RewardAccountV2(*d)),
        );

        Ok(())
    }

    pub fn update_reward_balance<P>(
        tree: &mut P,
        account: &P::Index,
        amount: P::Element,
    ) -> anyhow::Result<()>
    where
        P: UniversalMerkleTreeScheme<Element = RewardAmount>,
        P::Index: Borrow<<P as MerkleTreeScheme>::Index> + std::fmt::Display,
    {
        let mut err = None;
        tree.update_with(account.clone(), |balance| {
            let balance = balance.copied();
            match balance.unwrap_or_default().0.checked_add(amount.0) {
                Some(updated) => Some(updated.into()),
                None => {
                    err = Some(format!("overflowed reward balance for account {account}"));
                    balance
                },
            }
        })?;

        if let Some(error) = err {
            tracing::warn!(error);
            bail!(error)
        }

        Ok(())
    }

    pub fn apply_rewards(
        &mut self,
        version: Version,
        state: &mut ValidatedState,
    ) -> anyhow::Result<()> {
        let computed_rewards = self.compute_rewards()?;

        if version <= EPOCH_VERSION {
            for (address, reward) in computed_rewards.all_rewards() {
                Self::update_reward_balance(
                    &mut state.reward_merkle_tree_v1,
                    &RewardAccountV1(address),
                    reward,
                )?;
                tracing::debug!(%address, %reward, "applied v1 rewards");
            }
        } else {
            for (address, reward) in computed_rewards.all_rewards() {
                Self::update_reward_balance(
                    &mut state.reward_merkle_tree_v2,
                    &RewardAccountV2(address),
                    reward,
                )?;
                tracing::debug!(%address, %reward, "applied v2 rewards");
            }
        }

        self.total_distributed += self.block_reward();

        Ok(())
    }

    /// Computes the reward in a block for the validator and its delegators
    /// based on the commission rate, individual delegator stake, and total block reward.
    ///
    /// The block reward is distributed among the delegators first based on their stake,
    /// with the remaining amount from the block reward given to the validator as the commission.
    /// Any minor discrepancies due to rounding off errors are adjusted in the leader reward
    /// to ensure the total reward is exactly equal to block reward.
    pub fn compute_rewards(&self) -> anyhow::Result<ComputedRewards> {
        ensure!(
            self.validator.commission <= COMMISSION_BASIS_POINTS,
            "commission must not exceed {COMMISSION_BASIS_POINTS}"
        );

        let mut rewards = Vec::new();

        let total_reward = self.block_reward.0;
        let delegators_ratio_basis_points = U256::from(COMMISSION_BASIS_POINTS)
            .checked_sub(U256::from(self.validator.commission))
            .context("overflow")?;
        let delegators_reward = delegators_ratio_basis_points
            .checked_mul(total_reward)
            .context("overflow")?;

        // Distribute delegator rewards
        let total_stake = self.validator.stake;
        let mut delegators_total_reward_distributed = U256::from(0);
        for (delegator_address, delegator_stake) in &self.validator.delegators {
            let delegator_reward = RewardAmount::from(
                (delegator_stake
                    .checked_mul(delegators_reward)
                    .context("overflow")?
                    .checked_div(total_stake)
                    .context("overflow")?)
                .checked_div(U256::from(COMMISSION_BASIS_POINTS))
                .context("overflow")?,
            );

            delegators_total_reward_distributed += delegator_reward.0;

            rewards.push((*delegator_address, delegator_reward));
        }

        let leader_commission = total_reward
            .checked_sub(delegators_total_reward_distributed)
            .context("overflow")?;

        Ok(ComputedRewards::new(
            rewards,
            self.validator.account,
            leader_commission.into(),
        ))
    }
}

/// Distributes the block reward for a given block height
///
/// Rewards are only distributed if the block belongs to an epoch beyond the second epoch.
///
/// The function also calculates the appropriate reward (fixed or dynamic) based
/// on the protocol version.
pub async fn distribute_block_reward(
    instance_state: &NodeState,
    validated_state: &mut ValidatedState,
    parent_leaf: &Leaf2,
    view_number: ViewNumber,
    version: Version,
) -> anyhow::Result<Option<RewardDistributor>> {
    let height = parent_leaf.height() + 1;

    let epoch_height = instance_state
        .epoch_height
        .context("epoch height not found")?;
    let epoch = EpochNumber::new(epoch_from_block_number(height, epoch_height));
    let coordinator = instance_state.coordinator.clone();
    let first_epoch = coordinator.membership().first_epoch();

    // Rewards are distributed only if the current epoch is not the first or second epoch
    // this is because we don't have stake table from the contract for the first two epochs
    if epoch <= first_epoch + 1 {
        return Ok(None);
    }

    // Determine who the block leader is for this view and ensure missing block
    // rewards are fetched from peers if needed.

    let leader = get_leader_and_fetch_missing_rewards(
        instance_state,
        validated_state,
        parent_leaf,
        view_number,
    )
    .await?;

    let parent_header = parent_leaf.block_header();

    // Initialize the total rewards distributed so far in this block.
    let mut previously_distributed = parent_header.total_reward_distributed().unwrap_or_default();

    // Decide whether to use a fixed or dynamic block reward.
    let block_reward = if version == DRB_AND_HEADER_UPGRADE_VERSION {
        instance_state
            .block_reward(EpochNumber::new(*epoch))
            .await
            .with_context(|| format!("block reward is None for epoch {epoch}"))?
    } else {
        instance_state.fixed_block_reward().await?
    };

    // If we are in the DRB + header upgrade
    // and the parent block is from V3 (which does not have a previously distributed reward field),
    // we need to recompute the previously distributed rewards
    // using the fixed block reward and the number of blocks in which fixed reward was distributed
    if version == DRB_AND_HEADER_UPGRADE_VERSION && parent_header.version() == EPOCH_VERSION {
        ensure!(
            instance_state.epoch_start_block != 0,
            "epoch_start_block is zero"
        );

        let fixed_block_reward = instance_state.fixed_block_reward().await?;

        // Compute the first block where rewards start being distributed.
        // Rewards begin only after the first two epochs
        // Example:
        //   epoch_height = 10, first_epoch = 1
        // first_reward_block = 21
        let first_reward_block = (*first_epoch + 1) * epoch_height + 1;
        // We only compute fixed reward distribured so far
        // once the current block
        // is beyond the first rewardable block.
        if height > first_reward_block {
            // If v4 upgrade started at block 101, and first_reward_block is 21:
            // total_distributed = (101 - 21) * fixed_block_reward
            let blocks = height.checked_sub(first_reward_block).with_context(|| {
                format!("height ({height}) - first_reward_block ({first_reward_block}) underflowed")
            })?;
            previously_distributed = U256::from(blocks)
                .checked_mul(fixed_block_reward.0)
                .with_context(|| {
                    format!(
                        "overflow during total_distributed calculation: blocks={blocks}, \
                         fixed_block_reward={}",
                        fixed_block_reward.0
                    )
                })?
                .into();
        }
    }

    if block_reward.0.is_zero() {
        tracing::info!("block reward is zero. height={height}. epoch={epoch}");
        return Ok(None);
    }

    let mut reward_distributor =
        RewardDistributor::new(leader, block_reward, previously_distributed);

    reward_distributor.apply_rewards(version, validated_state)?;

    Ok(Some(reward_distributor))
}

pub async fn get_leader_and_fetch_missing_rewards(
    instance_state: &NodeState,
    validated_state: &mut ValidatedState,
    parent_leaf: &Leaf2,
    view: ViewNumber,
) -> anyhow::Result<AuthenticatedValidator<BLSPubKey>> {
    let parent_height = parent_leaf.height();
    let parent_view = parent_leaf.view_number();
    let new_height = parent_height + 1;

    let epoch_height = instance_state
        .epoch_height
        .context("epoch height not found")?;
    if epoch_height == 0 {
        bail!("epoch height is 0. can not catchup reward accounts");
    }
    let epoch = EpochNumber::new(epoch_from_block_number(new_height, epoch_height));

    let coordinator = instance_state.coordinator.clone();

    let membership = coordinator.membership_for_epoch(epoch)?;

    let snapshot = membership.snapshot();

    let leader: PubKey = snapshot
        .leader(view)
        .context(format!("leader for epoch {epoch:?} not found"))?;

    tracing::debug!("Selected leader: {leader} for view {view} and epoch {epoch}");

    let validator = snapshot
        .validator_config(&leader)
        .context("validator not found")?;

    let parent_header = parent_leaf.block_header();

    if parent_header.version() <= EPOCH_VERSION {
        let mut reward_accounts = HashSet::new();
        reward_accounts.insert(validator.account.into());
        let delegators = validator
            .delegators
            .keys()
            .cloned()
            .map(|a| a.into())
            .collect::<Vec<RewardAccountV2>>();

        reward_accounts.extend(delegators.clone());

        let accts: HashSet<_> = reward_accounts
            .into_iter()
            .map(RewardAccountV1::from)
            .collect();
        let missing_reward_accts = validated_state.forgotten_reward_accounts_v1(accts);

        if !missing_reward_accts.is_empty() {
            tracing::warn!(
                parent_height,
                ?parent_view,
                ?missing_reward_accts,
                "fetching missing v1 reward accounts from peers"
            );

            let missing_account_proofs = instance_state
                .state_catchup
                .fetch_reward_accounts_v1(
                    instance_state,
                    parent_height,
                    parent_view,
                    validated_state.reward_merkle_tree_v1.commitment(),
                    missing_reward_accts,
                )
                .await?;

            for proof in missing_account_proofs.iter() {
                proof
                    .remember(&mut validated_state.reward_merkle_tree_v1)
                    .expect("proof previously verified");
            }
        }
    } else {
        let reward_accounts = Arc::new(
            std::iter::once(validator.account.into())
                .chain(validator.delegators.keys().cloned().map(Into::into))
                .collect::<Vec<_>>(),
        );

        let reward_merkle_tree_root = validated_state.reward_merkle_tree_v2.commitment();
        if forgotten_accounts_include(&validated_state.reward_merkle_tree_v2, &reward_accounts) {
            tracing::warn!(
                parent_height,
                ?parent_view,
                %reward_merkle_tree_root,
                "fetching reward merkle tree from peers"
            );

            validated_state.reward_merkle_tree_v2 = instance_state
                .state_catchup
                .fetch_reward_merkle_tree_v2(
                    parent_height,
                    parent_view,
                    reward_merkle_tree_root,
                    reward_accounts,
                )
                .await?
                .tree;

            tracing::warn!(
                parent_height,
                ?parent_view,
                %reward_merkle_tree_root,
                "successfully fetched reward merkle tree from peers"
            );
        }
    }

    Ok(validator.clone())
}

/// Result of epoch rewards calculation.
#[derive(Debug, Clone)]
pub struct EpochRewardsResult {
    /// The epoch this calculation was for.
    pub epoch: EpochNumber,
    /// The updated reward merkle tree with all rewards applied.
    pub reward_tree: RewardMerkleTreeV2,
    /// Total amount of rewards distributed in this epoch.
    pub total_distributed: RewardAmount,
    /// Set of all reward accounts that were modified.
    pub changed_accounts: HashSet<RewardAccountV2>,
}

/// Manages a single background epoch reward calculation.
/// Each consumer (consensus and state loop) should have its own instance.
#[derive(Debug, Default)]
pub struct EpochRewardsCalculator {
    /// The currently pending calculation, if any.
    pending: Option<PendingRewards>,
    /// The last result handed out. One node can apply the same epoch boundary twice (a leader
    /// builds the block, then validates it), and the second application must reuse the result:
    /// recomputing it throws away the in-memory leader counts and fetches the epoch's last leaf
    /// through catchup instead.
    applied: Option<EpochRewardsResult>,
}

/// A background reward calculation and the inputs that distinguish it.
#[derive(Debug)]
struct PendingRewards {
    epoch: EpochNumber,
    /// The in-memory leader counts the task was started with, or `None` if it recovers them from
    /// the epoch's last leaf.
    leader_counts: Option<LeaderCounts>,
    handle: JoinHandle<anyhow::Result<EpochRewardsResult>>,
}

impl EpochRewardsCalculator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Check if the result for `epoch` is being calculated or was already handed out.
    pub fn is_calculating(&self, epoch: EpochNumber) -> bool {
        self.pending.as_ref().is_some_and(|p| p.epoch == epoch)
            || self.applied.as_ref().is_some_and(|r| r.epoch == epoch)
    }

    /// Retrieve the completed reward calculation for `epoch`.
    ///
    /// Returns `None` when there is no pending task or earlier result for the requested epoch.
    /// Otherwise awaits the task and returns `Some(Ok(result))` on success or
    /// `Some(Err(..))` if it failed or panicked
    pub async fn get_result(
        &mut self,
        epoch: EpochNumber,
    ) -> Option<anyhow::Result<EpochRewardsResult>> {
        if let Some(applied) = self.applied.as_ref().filter(|r| r.epoch == epoch) {
            return Some(Ok(applied.clone()));
        }
        let pending = self.pending.take()?;
        if pending.epoch != epoch {
            // Not the epoch we're looking for — put the task back.
            self.pending = Some(pending);
            return None;
        }

        let result = match pending.handle.await {
            Ok(Ok(result)) => {
                tracing::info!(%epoch, total = %result.total_distributed.0, "epoch rewards calculation completed");
                self.applied = Some(result.clone());
                Ok(result)
            },
            Ok(Err(e)) => {
                tracing::error!(%epoch, error = %e, "epoch rewards calculation failed");
                Err(e)
            },
            Err(e) => {
                tracing::error!(%epoch, error = %e, "epoch rewards task panicked");
                Err(anyhow::Error::new(e).context("epoch rewards task panicked"))
            },
        };
        Some(result)
    }

    /// Drop the result and any pending task for `epoch`.
    ///
    /// Called when the result for `epoch` did not match the root a boundary proposal committed
    /// to. That result was computed from the leader counts of an unfinalized boundary proposal,
    /// which may have failed, so it cannot be trusted for the next proposal either. Dropping it
    /// lets the next application of the boundary start a task that recovers the counts from the
    /// epoch's decided last leaf, which the cached result would otherwise suppress.
    pub fn discard(&mut self, epoch: EpochNumber) {
        if self.applied.take_if(|r| r.epoch == epoch).is_some() {
            tracing::warn!(%epoch, "discarding applied epoch rewards result");
        }
        if let Some(pending) = self.pending.take_if(|p| p.epoch == epoch) {
            tracing::warn!(%epoch, "discarding pending epoch rewards task");
            pending.handle.abort();
        }
    }

    /// Start a background task that calculates epoch rewards.
    /// Does nothing if calculation is already in progress for this epoch with the same leader
    /// counts, or if `leader_counts` is `None` and a task will recover them anyway.
    /// Aborts any stale pending task since only one epoch matters at a time.
    pub fn spawn_background_task(
        &mut self,
        epoch: EpochNumber,
        epoch_height: u64,
        reward_tree: RewardMerkleTreeV2,
        instance_state: NodeState,
        coordinator: EpochMembershipCoordinator<SeqTypes>,
        leader_counts: Option<LeaderCounts>,
    ) {
        if !self.needs_spawn(epoch, leader_counts.as_ref()) {
            tracing::debug!(%epoch, "calculation already in progress, skipping");
            return;
        }

        // Abort any stale pending task.
        if let Some(stale) = self.pending.take() {
            tracing::info!(stale_epoch = %stale.epoch, %epoch, "aborting stale epoch rewards task");
            stale.handle.abort();
        }

        tracing::info!(
            %epoch,
            has_leader_counts = leader_counts.is_some(),
            "starting background epoch rewards task"
        );

        let handle = tokio::spawn(async move {
            Self::fetch_and_calculate(
                epoch,
                epoch_height,
                reward_tree,
                instance_state,
                coordinator,
                leader_counts,
            )
            .await
        });
        self.pending = Some(PendingRewards {
            epoch,
            leader_counts,
            handle,
        });
    }

    /// Whether a task for `epoch` has to be (re)started.
    ///
    /// Two proposals for one boundary block at different views have different leaders, so they
    /// carry different leader counts. A pending task started from one of them is replaced when
    /// the other is applied, so the task always reflects the last boundary block this node applied.
    fn needs_spawn(&self, epoch: EpochNumber, leader_counts: Option<&LeaderCounts>) -> bool {
        match &self.pending {
            Some(p) if p.epoch == epoch => {
                leader_counts.is_some_and(|lc| p.leader_counts.as_ref() != Some(lc))
            },
            _ => !self.applied.as_ref().is_some_and(|r| r.epoch == epoch),
        }
    }

    async fn fetch_and_calculate(
        epoch: EpochNumber,
        epoch_height: u64,
        mut reward_tree: RewardMerkleTreeV2,
        instance_state: NodeState,
        coordinator: EpochMembershipCoordinator<SeqTypes>,
        leader_counts: Option<LeaderCounts>,
    ) -> anyhow::Result<EpochRewardsResult> {
        let epoch_last_block_height = (*epoch) * epoch_height;

        tracing::info!(
            %epoch,
            epoch_last_block_height,
            has_leader_counts = leader_counts.is_some(),
            "fetch_and_calculate: starting"
        );

        // Ensure stake table is available for this epoch
        if let Err(err) = coordinator.membership_for_epoch(epoch) {
            tracing::info!(%epoch, "stake table missing for epoch, triggering catchup: {err:#}");
            coordinator
                .wait_for_catchup(epoch)
                .await
                .context(format!("failed to catch up for epoch={epoch}"))?;
        }

        // Get leader_counts for this epoch if not provided
        let leader_counts = if let Some(lc) = leader_counts {
            lc
        } else {
            // Fetch the leaf at the last block of the epoch so we can verify
            // the header via QC against the stake table
            let leaf = instance_state
                .state_catchup
                .as_ref()
                .fetch_leaf(coordinator.clone(), epoch_last_block_height)
                .await
                .with_context(|| {
                    format!(
                        "failed to fetch leaf at height {epoch_last_block_height} for epoch \
                         {epoch}"
                    )
                })?;
            let header = leaf.block_header();

            tracing::info!(
                %epoch,
                header_height = header.height(),
                header_version = %header.version(),
                header_reward_merkle_tree_root = %header.reward_merkle_tree_root(),
                "fetch_and_calculate: fetched leaf"
            );

            if header.version() < EPOCH_REWARD_VERSION {
                tracing::info!(
                    %epoch,
                    header_version = %header.version(),
                    "no rewards to distribute"
                );
                return Ok(EpochRewardsResult {
                    epoch,
                    reward_tree,
                    total_distributed: RewardAmount::default(),
                    changed_accounts: HashSet::new(),
                });
            }

            // Validate the reward merkle tree against the header commitment.
            // If they don't match, use an empty tree so the rebuild logic
            // will fetch all accounts from peers.
            // This should never happen though because we are passing parent reward merkle tree
            // which is only changed once per epoch
            let expected_root = header.reward_merkle_tree_root().right();
            let actual_root = reward_tree.commitment();
            if expected_root != Some(actual_root) {
                tracing::warn!(
                    %epoch,
                    ?expected_root,
                    ?actual_root,
                    "reward merkle tree root mismatch, using empty tree"
                );
                reward_tree = RewardMerkleTreeV2::new(REWARD_MERKLE_TREE_V2_HEIGHT);
            }

            *header
                .leader_counts()
                .expect("V6+ header must have leader_counts")
        };

        let snapshot = coordinator
            .membership()
            .snapshot(epoch)
            .with_context(|| format!("no committee for epoch={epoch}"))?;
        let validator_leader_counts = ValidatorLeaderCounts::new(&snapshot, leader_counts)?;
        let block_reward = snapshot
            .epoch_block_reward()
            .context("block reward not found for epoch")?;

        tracing::info!(
            %epoch,
            %block_reward,
            "fetch_and_calculate: got block_reward"
        );

        // Check if we're missing accounts that need to be in the tree
        let accounts_to_update = validator_leader_counts.all_reward_accounts();

        let missing_accounts: Vec<_> = accounts_to_update
            .iter()
            .filter(|account| reward_tree.lookup(**account).expect_not_in_memory().is_ok())
            .cloned()
            .collect();

        // If we have missing accounts, fetch the reward merkle tree from peers
        // with the missing accounts included
        if !missing_accounts.is_empty() {
            tracing::info!(
                %epoch,
                num_missing = missing_accounts.len(),
                "missing accounts detected, fetching reward merkle tree from peers"
            );

            let reward_merkle_tree_root = reward_tree.commitment();
            reward_tree = instance_state
                .state_catchup
                .as_ref()
                .fetch_reward_merkle_tree_v2(
                    epoch_last_block_height,
                    ViewNumber::new(0),
                    reward_merkle_tree_root,
                    Arc::new(missing_accounts),
                )
                .await
                .with_context(|| {
                    format!(
                        "failed to fetch reward merkle tree at height {epoch_last_block_height} \
                         for epoch {epoch}"
                    )
                })?
                .tree;

            tracing::info!(
                %epoch,
                reward_tree_commitment = %reward_tree.commitment(),
                "reward tree fetched successfully"
            );
        }

        tracing::info!(
            %epoch,
            reward_tree_commitment = %reward_tree.commitment(),
            "starting final epoch calculation"
        );

        Self::calculate_all_rewards(epoch, validator_leader_counts, reward_tree, block_reward).await
    }

    /// Calculate all rewards for the epoch and update the reward tree.
    async fn calculate_all_rewards(
        epoch: EpochNumber,
        validator_leader_counts: ValidatorLeaderCounts,
        mut reward_tree: RewardMerkleTreeV2,
        block_reward: RewardAmount,
    ) -> anyhow::Result<EpochRewardsResult> {
        let mut total_distributed = U256::ZERO;
        let mut changed_accounts = HashSet::new();

        for (validator, count) in validator_leader_counts.active_leaders() {
            // validator_reward = count * block_reward
            let validator_reward = block_reward
                .0
                .checked_mul(U256::from(count))
                .context("overflow in validator reward calculation")?;

            if validator_reward.is_zero() {
                continue;
            }

            changed_accounts.insert(RewardAccountV2(validator.account));
            changed_accounts.extend(validator.delegators.keys().map(|d| RewardAccountV2(*d)));

            let distributor = RewardDistributor::new(
                validator.clone(),
                RewardAmount(validator_reward),
                Default::default(),
            );

            let computed_rewards = distributor.compute_rewards()?;

            for (address, reward) in computed_rewards.all_rewards() {
                RewardDistributor::update_reward_balance(
                    &mut reward_tree,
                    &RewardAccountV2(address),
                    reward,
                )?;
                tracing::debug!(%epoch, %address, %reward, "applied epoch reward");
            }

            total_distributed += validator_reward;
        }

        tracing::info!(
            %epoch,
            total_distributed = %total_distributed,
            num_changed_accounts = changed_accounts.len(),
            "epoch rewards calculation complete"
        );

        Ok(EpochRewardsResult {
            epoch,
            reward_tree,
            total_distributed: RewardAmount(total_distributed),
            changed_accounts,
        })
    }
}

#[cfg(test)]
pub mod tests {

    use jf_merkle_tree_compat::prelude::Sha3Node;
    use rstest::rstest;

    use super::*;
    use crate::v0::impls::fee_info::test::replace_node_with_branch;

    #[rstest]
    #[case::shorter(7)]
    #[case::taller(21)]
    fn test_prove_v1_rejects_a_tree_of_another_height(#[case] height: u64) {
        let account = Address::repeat_byte(1);
        let tree = RewardMerkleTreeV1::from_kv_set(
            REWARD_MERKLE_TREE_V1_HEIGHT,
            [(RewardAccountV1(account), RewardAmount::from(1))],
        )
        .unwrap();
        let mut json = serde_json::to_value(&tree).unwrap();
        json["height"] = height.into();
        let tree: RewardMerkleTreeV1 = serde_json::from_value(json).unwrap();

        assert!(RewardAccountProofV1::prove(&tree, account).is_none());
    }

    #[test]
    fn test_verify_snapshot_v1_accepts_a_retained_snapshot() {
        let [one, two, absent] = [1, 2, 3].map(|byte| RewardAccountV1(Address::repeat_byte(byte)));
        let full = RewardMerkleTreeV1::from_kv_set(
            REWARD_MERKLE_TREE_V1_HEIGHT,
            [(one, RewardAmount::from(1)), (two, RewardAmount::from(2))],
        )
        .unwrap();
        let accounts = [one, two, absent];
        let mut snapshot = RewardMerkleTreeV1::from_commitment(full.commitment());
        for account in accounts {
            let (proof, _) = RewardAccountProofV1::prove(&full, account.0).unwrap();
            proof.remember(&mut snapshot).unwrap();
        }

        RewardAccountProofV1::verify_snapshot(&snapshot, &accounts, &full.commitment()).unwrap();
    }

    #[rstest]
    #[case::root_without_children(0, 0)]
    #[case::branch_at_leaf_height(REWARD_MERKLE_TREE_V1_HEIGHT, RewardMerkleTreeV1::ARITY)]
    fn test_verify_snapshot_v1_rejects_a_misshaped_branch(
        #[case] depth: usize,
        #[case] arity: usize,
    ) {
        let account = RewardAccountV1(Address::repeat_byte(1));
        let tree = RewardMerkleTreeV1::from_kv_set(
            REWARD_MERKLE_TREE_V1_HEIGHT,
            [(account, RewardAmount::from(1))],
        )
        .unwrap();
        let mut json = serde_json::to_value(&tree).unwrap();
        replace_node_with_branch(&mut json, depth, arity);
        let snapshot: RewardMerkleTreeV1 = serde_json::from_value(json).unwrap();

        assert!(
            RewardAccountProofV1::verify_snapshot(&snapshot, &[account], &tree.commitment())
                .is_err()
        );
    }

    #[test]
    fn test_verify_v1_rejects_a_proof_with_a_rewritten_branch_value() {
        let present = Address::repeat_byte(1);
        let mut absent = present;
        absent.0[0] = 2;
        let tree = RewardMerkleTreeV1::from_kv_set(
            REWARD_MERKLE_TREE_V1_HEIGHT,
            [(RewardAccountV1(present), RewardAmount::from(1))],
        )
        .unwrap();
        let (mut proof, _) = RewardAccountProofV1::prove(&tree, absent).unwrap();
        let RewardMerkleProofV1::Absence(path) = &mut proof.proof else {
            panic!("expected an absence proof");
        };
        let Some(MerkleNode::Branch {
            value: root,
            children,
        }) = path.proof.last_mut()
        else {
            panic!("expected a branch at the root");
        };
        let (MerkleNode::Branch { value, .. } | MerkleNode::ForgettenSubtree { value }) =
            Arc::make_mut(&mut children[usize::from(absent.0[19])])
        else {
            panic!("expected a node on the path below the root");
        };
        *value = *root;

        assert!(proof.verify(&tree.commitment()).is_err());
    }

    #[test]
    fn test_verify_v1_rejects_a_proof_with_a_subtree_below_the_root() {
        let present = Address::repeat_byte(1);
        let mut absent = present;
        absent.0[0] = 2;
        let tree = RewardMerkleTreeV1::from_kv_set(
            REWARD_MERKLE_TREE_V1_HEIGHT,
            [(RewardAccountV1(present), RewardAmount::from(1))],
        )
        .unwrap();
        let (mut proof, _) = RewardAccountProofV1::prove(&tree, absent).unwrap();
        let RewardMerkleProofV1::Absence(path) = &mut proof.proof else {
            panic!("expected an absence proof");
        };
        let Some(MerkleNode::Branch { children, .. }) = path.proof.last_mut() else {
            panic!("expected a branch at the root");
        };
        let on_path = &mut children[usize::from(absent.0[19])];
        *on_path = Arc::new(MerkleNode::Branch {
            value: on_path.value(),
            children: vec![],
        });

        assert!(proof.verify(&tree.commitment()).is_err());
    }

    #[test]
    fn test_verify_v1_rejects_a_proof_with_a_rewritten_leaf_value() {
        let account = Address::repeat_byte(1);
        let tree = RewardMerkleTreeV1::from_kv_set(
            REWARD_MERKLE_TREE_V1_HEIGHT,
            [(RewardAccountV1(account), RewardAmount::from(1))],
        )
        .unwrap();
        let (mut proof, _) = RewardAccountProofV1::prove(&tree, account).unwrap();
        let RewardMerkleProofV1::Presence(path) = &mut proof.proof else {
            panic!("expected a presence proof");
        };
        let Some(MerkleNode::Leaf { value, .. }) = path.proof.first_mut() else {
            panic!("expected a leaf");
        };
        *value = Sha3Node::default();

        assert!(proof.verify(&tree.commitment()).is_err());
    }

    #[test]
    fn test_verify_v1_rejects_a_proof_with_a_leaf_at_another_position() {
        let [account, other] = [1, 2].map(|byte| RewardAccountV1(Address::repeat_byte(byte)));
        let tree = RewardMerkleTreeV1::from_kv_set(
            REWARD_MERKLE_TREE_V1_HEIGHT,
            [
                (account, RewardAmount::from(1)),
                (other, RewardAmount::from(2)),
            ],
        )
        .unwrap();
        let (mut proof, _) = RewardAccountProofV1::prove(&tree, account.0).unwrap();
        let RewardMerkleProofV1::Presence(path) = &mut proof.proof else {
            panic!("expected a presence proof");
        };
        let Some(MerkleNode::Leaf { pos, .. }) = path.proof.first_mut() else {
            panic!("expected a leaf");
        };
        *pos = other;

        assert!(proof.verify(&tree.commitment()).is_err());
    }

    #[test]
    fn test_verify_v1_rejects_a_proof_with_a_forgotten_empty_sibling() {
        let account = Address::repeat_byte(1);
        let tree = RewardMerkleTreeV1::from_kv_set(
            REWARD_MERKLE_TREE_V1_HEIGHT,
            [(RewardAccountV1(account), RewardAmount::from(1))],
        )
        .unwrap();
        let (mut proof, _) = RewardAccountProofV1::prove(&tree, account).unwrap();
        let RewardMerkleProofV1::Presence(path) = &mut proof.proof else {
            panic!("expected a presence proof");
        };
        let Some(MerkleNode::Branch { children, .. }) = path.proof.last_mut() else {
            panic!("expected a branch at the root");
        };
        let Some(sibling) = children
            .iter_mut()
            .find(|child| matches!(***child, MerkleNode::Empty))
        else {
            panic!("expected an empty sibling");
        };
        *sibling = Arc::new(MerkleNode::ForgettenSubtree {
            value: Sha3Node::default(),
        });

        assert!(proof.verify(&tree.commitment()).is_err());
    }

    fn make_distributor(commission: u16) -> RewardDistributor {
        RewardDistributor::new(
            AuthenticatedValidator::mock_with_commission(commission),
            RewardAmount(U256::from(1902000000000000000_u128)),
            U256::ZERO.into(),
        )
    }

    fn total_rewards(rewards: ComputedRewards) -> U256 {
        rewards
            .all_rewards()
            .iter()
            .fold(U256::ZERO, |acc, (_, r)| acc + r.0)
    }

    /// A leader builds an epoch's boundary block and then validates it, so the calculator is
    /// asked for the previous epoch's result twice. The second ask must get the same result, and
    /// must not read as a missing calculation that would be restarted without leader counts.
    #[tokio::test]
    async fn test_epoch_rewards_result_survives_reapplying_a_boundary() {
        let epoch = EpochNumber::new(3);
        let result = EpochRewardsResult {
            epoch,
            reward_tree: RewardMerkleTreeV2::new(REWARD_MERKLE_TREE_V2_HEIGHT),
            total_distributed: RewardAmount(U256::from(7)),
            changed_accounts: HashSet::new(),
        };
        let mut calculator = EpochRewardsCalculator::new();
        let ready = result.clone();
        calculator.pending = Some(PendingRewards {
            epoch,
            leader_counts: None,
            handle: tokio::spawn(async move { Ok(ready) }),
        });

        let first = calculator.get_result(epoch).await.unwrap().unwrap();
        assert!(calculator.is_calculating(epoch));
        let second = calculator.get_result(epoch).await.unwrap().unwrap();

        assert_eq!(first.epoch, epoch);
        assert_eq!(second.epoch, epoch);
        assert_eq!(second.total_distributed, result.total_distributed);
    }

    /// A result computed from a failed boundary proposal's leader counts does not match the
    /// decided header's root. Discarding it must reopen the eager leaf-recovering start, which
    /// the cached result otherwise suppresses at every retry of the boundary.
    #[tokio::test]
    async fn test_epoch_rewards_discard_reopens_recovery_after_root_mismatch() {
        let epoch = EpochNumber::new(3);
        let result = EpochRewardsResult {
            epoch,
            reward_tree: RewardMerkleTreeV2::new(REWARD_MERKLE_TREE_V2_HEIGHT),
            total_distributed: RewardAmount(U256::from(7)),
            changed_accounts: HashSet::new(),
        };
        let mut calculator = EpochRewardsCalculator::new();
        calculator.pending = Some(PendingRewards {
            epoch,
            leader_counts: Some([1; crate::v0_3::MAX_VALIDATORS]),
            handle: tokio::spawn(async move { Ok(result) }),
        });
        calculator.get_result(epoch).await.unwrap().unwrap();
        assert!(calculator.is_calculating(epoch));
        assert!(!calculator.needs_spawn(epoch, None));

        // Discarding another epoch leaves the result alone.
        calculator.discard(epoch + 1);
        assert!(calculator.is_calculating(epoch));

        calculator.discard(epoch);

        assert!(!calculator.is_calculating(epoch));
        assert!(calculator.needs_spawn(epoch, None));
        assert!(calculator.get_result(epoch).await.is_none());
    }

    #[tokio::test]
    async fn test_epoch_rewards_discard_aborts_pending_task() {
        let epoch = EpochNumber::new(3);
        let mut calculator = EpochRewardsCalculator::new();
        calculator.pending = Some(PendingRewards {
            epoch,
            leader_counts: Some([1; crate::v0_3::MAX_VALIDATORS]),
            handle: tokio::spawn(std::future::pending()),
        });

        calculator.discard(epoch);

        assert!(!calculator.is_calculating(epoch));
        assert!(calculator.pending.is_none());
    }

    /// Two proposals for one boundary block (views `v` and `v+1`) carry different leader counts.
    /// Applying the second must restart the next epoch's task with its counts; a reapplication
    /// with the same counts, or an eager start without counts, must keep the pending task.
    #[tokio::test]
    async fn test_epoch_rewards_task_restarts_on_different_leader_counts() {
        let epoch = EpochNumber::new(3);
        let counts_v: LeaderCounts = [1; crate::v0_3::MAX_VALIDATORS];
        let mut counts_v1 = counts_v;
        counts_v1[0] += 1;

        let mut calculator = EpochRewardsCalculator::new();
        calculator.pending = Some(PendingRewards {
            epoch,
            leader_counts: Some(counts_v),
            handle: tokio::spawn(std::future::pending()),
        });

        assert!(!calculator.needs_spawn(epoch, Some(&counts_v)));
        assert!(!calculator.needs_spawn(epoch, None));
        assert!(calculator.needs_spawn(epoch, Some(&counts_v1)));
        assert!(calculator.needs_spawn(epoch + 1, None));
    }

    // TODO: current tests are just sanity checks, we need more.

    #[test]
    fn test_reward_calculation_sanity_checks() {
        // This test verifies that the total rewards distributed match the block reward. Due to
        // rounding effects in distribution, the validator may receive a slightly higher amount
        // because the remainder after delegator distribution is sent to the validator.

        let distributor = make_distributor(500);
        let rewards = distributor.compute_rewards().unwrap();
        assert_eq!(total_rewards(rewards.clone()), distributor.block_reward.0);

        let distributor = make_distributor(0);
        let rewards = distributor.compute_rewards().unwrap();
        assert_eq!(total_rewards(rewards.clone()), distributor.block_reward.0);

        let distributor = make_distributor(10000);
        let rewards = distributor.compute_rewards().unwrap();
        assert_eq!(total_rewards(rewards.clone()), distributor.block_reward.0);
        let leader_commission = rewards.leader_commission();
        assert_eq!(*leader_commission, distributor.block_reward);

        let distributor = make_distributor(10001);
        assert!(
            distributor
                .compute_rewards()
                .err()
                .unwrap()
                .to_string()
                .contains("must not exceed")
        );
    }

    #[test]
    fn test_compute_rewards_validator_commission() {
        let distributor = make_distributor(0);
        let rewards = distributor.compute_rewards().unwrap();
        let leader_commission = rewards.leader_commission();
        let percentage =
            leader_commission.0 * U256::from(COMMISSION_BASIS_POINTS) / distributor.block_reward.0;
        assert_eq!(percentage, U256::ZERO);

        // 3%
        let distributor = make_distributor(300);
        let rewards = distributor.compute_rewards().unwrap();
        let leader_commission = rewards.leader_commission();
        let percentage =
            leader_commission.0 * U256::from(COMMISSION_BASIS_POINTS) / distributor.block_reward.0;
        println!("percentage: {percentage:?}");
        assert_eq!(percentage, U256::from(300));

        //100%
        let distributor = make_distributor(10000);
        let rewards = distributor.compute_rewards().unwrap();
        let leader_commission = rewards.leader_commission();
        assert_eq!(*leader_commission, distributor.block_reward);
    }
}
