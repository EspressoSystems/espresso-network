// Copyright (c) 2021-2024 Espresso Systems (espressosys.com)
// This file is part of the HotShot repository.

// You should have received a copy of the MIT License
// along with the HotShot repository. If not, see <https://mit-license.org/>.

//! Vote, Accumulator, and Certificate Types

use std::{
    collections::{BTreeMap, HashMap},
    marker::PhantomData,
};

use alloy_primitives::{FixedBytes, U256};
use bitvec::{bitvec, vec::BitVec};
use committable::{Commitment, Committable};
use hotshot_utils::anytrace::*;
use tracing::error;
use vbs::version::Version;

use crate::{
    PeerConfig,
    data::ViewNumber,
    epoch_membership::EpochMembership,
    light_client::{LightClientState, StakeTableState},
    message::UpgradeLock,
    simple_certificate::{LightClientStateUpdateCertificateV2, Threshold},
    simple_vote::{LightClientStateUpdateVote2, VersionedVoteData, Voteable},
    stake_table::{HSStakeTable, StakeTableEntries},
    traits::{
        node_implementation::NodeType,
        signature_key::{
            LCV2StateSignatureKey, LCV3StateSignatureKey, SignatureKey, StakeTableEntryType,
            StateSignatureKey,
        },
    },
};

/// A simple vote that has a signer and commitment to the data voted on.
pub trait Vote<TYPES: NodeType>: HasViewNumber {
    /// Type of data commitment this vote uses.
    type Commitment: Voteable<TYPES>;

    /// Get the signature of the vote sender
    fn signature(&self) -> <TYPES::SignatureKey as SignatureKey>::PureAssembledSignatureType;
    /// Gets the data which was voted on by this vote
    fn date(&self) -> &Self::Commitment;
    /// Gets the Data commitment of the vote
    fn data_commitment(&self) -> Commitment<Self::Commitment>;

    /// Gets the public signature key of the votes creator/sender
    fn signing_key(&self) -> TYPES::SignatureKey;
}

/// Any type that is associated with a view
pub trait HasViewNumber {
    /// Returns the view number the type refers to.
    fn view_number(&self) -> ViewNumber;
}

/**
The certificate formed from the collection of signatures a committee.
The committee is defined by the `Membership` associated type.
The votes all must be over the `Commitment` associated type.
*/
pub trait Certificate<TYPES: NodeType, T>: HasViewNumber {
    /// The data commitment this certificate certifies.
    type Voteable: Voteable<TYPES>;

    /// Threshold Functions
    type Threshold: Threshold<TYPES>;

    /// Build a certificate from the data commitment and the quorum of signers
    fn create_signed_certificate(
        vote_commitment: Commitment<VersionedVoteData<TYPES, Self::Voteable>>,
        data: Self::Voteable,
        sig: <TYPES::SignatureKey as SignatureKey>::QcType,
        view: ViewNumber,
    ) -> Self;

    /// Checks if the cert is valid in the given epoch
    fn is_valid_cert(
        &self,
        stake_table: &[<TYPES::SignatureKey as SignatureKey>::StakeTableEntry],
        threshold: U256,
        upgrade_lock: &UpgradeLock<TYPES>,
    ) -> Result<()>;

    /// Get the list of signers given a certificate.
    fn signers(
        &self,
        stake_table: &[<TYPES::SignatureKey as SignatureKey>::StakeTableEntry],
        threshold: U256,
    ) -> Result<Vec<<TYPES::SignatureKey as SignatureKey>::VerificationKeyType>>;

    /// Returns the amount of stake needed to create this certificate
    // TODO: Make this a static ratio of the total stake of `Membership`
    fn threshold(membership: &EpochMembership<TYPES>) -> U256;

    /// Get  Stake Table from Membership implementation.
    fn stake_table(membership: &EpochMembership<TYPES>) -> HSStakeTable<TYPES>;

    /// Get Total Nodes from Membership implementation.
    fn total_nodes(membership: &EpochMembership<TYPES>) -> usize;

    /// Get  `StakeTableEntry` from Membership implementation.
    fn stake_table_entry(
        membership: &EpochMembership<TYPES>,
        pub_key: &TYPES::SignatureKey,
    ) -> Option<PeerConfig<TYPES>>;

    /// Get the commitment which was voted on
    fn data(&self) -> &Self::Voteable;

    /// Get the vote commitment which the votes commit to
    fn data_commitment(
        &self,
        upgrade_lock: &UpgradeLock<TYPES>,
    ) -> Result<Commitment<VersionedVoteData<TYPES, Self::Voteable>>>;
}
/// Mapping of vote commitment to the signer bit vector and the signatures, each under its
/// signer's stake table index.
type SignersMap<COMMITMENT, KEY> = HashMap<
    COMMITMENT,
    (
        BitVec,
        BTreeMap<usize, <KEY as SignatureKey>::PureAssembledSignatureType>,
    ),
>;

#[allow(clippy::type_complexity)]
/// Accumulates votes until a certificate is formed.  This implementation works for all simple vote and certificate pairs
pub struct VoteAccumulator<
    TYPES: NodeType,
    VOTE: Vote<TYPES>,
    CERT: Certificate<TYPES, VOTE::Commitment, Voteable = VOTE::Commitment>,
> {
    /// Map of all signatures accumulated so far
    pub vote_outcomes: VoteMap2<
        Commitment<VersionedVoteData<TYPES, <VOTE as Vote<TYPES>>::Commitment>>,
        TYPES::SignatureKey,
        <TYPES::SignatureKey as SignatureKey>::PureAssembledSignatureType,
    >,
    /// A bitvec to indicate which node is active and send out a valid signature for certificate aggregation, this automatically do uniqueness check
    /// And the signatures for certificate aggregation, which `assemble` takes in the order of
    /// their signers' stake table indices, not the order the votes arrived in
    pub signers: SignersMap<
        Commitment<VersionedVoteData<TYPES, <VOTE as Vote<TYPES>>::Commitment>>,
        TYPES::SignatureKey,
    >,
    /// Phantom data to specify the types this accumulator is for
    pub phantom: PhantomData<(TYPES, VOTE, CERT)>,
    /// version information
    pub upgrade_lock: UpgradeLock<TYPES>,
}

impl<
    TYPES: NodeType,
    VOTE: Vote<TYPES>,
    CERT: Certificate<TYPES, VOTE::Commitment, Voteable = VOTE::Commitment>,
> VoteAccumulator<TYPES, VOTE, CERT>
{
    pub fn new(upgrade_lock: UpgradeLock<TYPES>) -> Self {
        Self {
            vote_outcomes: HashMap::new(),
            signers: HashMap::new(),
            phantom: PhantomData,
            upgrade_lock,
        }
    }

    pub fn clear(&mut self) {
        self.vote_outcomes.clear();
        self.signers.clear();
    }

    /// Add a vote to the total accumulated votes for the given epoch.
    /// Returns the accumulator or the certificate if we
    /// have accumulated enough votes to exceed the threshold for creating a certificate.
    pub fn accumulate(&mut self, vote: &VOTE, membership: EpochMembership<TYPES>) -> Option<CERT> {
        let key = vote.signing_key();

        let vote_commitment = match VersionedVoteData::new(
            vote.date().clone(),
            vote.view_number(),
            &self.upgrade_lock,
        ) {
            Ok(data) => data.commit(),
            Err(e) => {
                tracing::warn!("Failed to generate versioned vote data: {e}");
                return None;
            },
        };

        if self.upgrade_lock.version(vote.view_number()).ok()? < (Version { major: 0, minor: 6 })
            && !key.validate(&vote.signature(), vote_commitment.as_ref())
        {
            error!("Invalid vote! Vote Data {:?}", vote.date());
            return None;
        }

        let stake_table_entry = CERT::stake_table_entry(&membership, &key)?;
        let stake_table = CERT::stake_table(&membership);
        let total_nodes = CERT::total_nodes(&membership);
        let threshold = CERT::threshold(&membership);

        let vote_node_id = stake_table
            .iter()
            .position(|x| *x == stake_table_entry.clone())?;

        let original_signature: <TYPES::SignatureKey as SignatureKey>::PureAssembledSignatureType =
            vote.signature();

        let (total_stake_casted, total_vote_map) = self
            .vote_outcomes
            .entry(vote_commitment)
            .or_insert_with(|| (U256::from(0), BTreeMap::new()));

        // Check for duplicate vote
        if total_vote_map.contains_key(&key) {
            return None;
        }
        let (signers, signatures) = self
            .signers
            .entry(vote_commitment)
            .or_insert((bitvec![0; total_nodes], BTreeMap::new()));
        if signers.get(vote_node_id).as_deref() == Some(&true) {
            error!("Node id is already in signers list");
            return None;
        }
        signers.set(vote_node_id, true);
        signatures.insert(vote_node_id, original_signature);

        *total_stake_casted += stake_table_entry.stake_table_entry.stake();
        total_vote_map.insert(key, (vote.signature(), vote_commitment));

        if *total_stake_casted >= threshold {
            // Assemble QC
            let stake_table_entries = StakeTableEntries::<TYPES>::from(stake_table).0;
            let real_qc_pp: <<TYPES as NodeType>::SignatureKey as SignatureKey>::QcParams<'_> =
                <TYPES::SignatureKey as SignatureKey>::public_parameter(
                    &stake_table_entries,
                    threshold,
                );

            let sig_list: Vec<_> = signatures.values().cloned().collect();
            let real_qc_sig = match <TYPES::SignatureKey as SignatureKey>::assemble(
                &real_qc_pp,
                signers.as_bitslice(),
                &sig_list,
            ) {
                Ok(sig) => sig,
                Err(e) => {
                    error!("Failed to assemble certificate: {e}");
                    return None;
                },
            };

            let cert = CERT::create_signed_certificate(
                vote_commitment,
                vote.date().clone(),
                real_qc_sig,
                vote.view_number(),
            );
            return Some(cert);
        }
        None
    }
}

/// Mapping of commitments to vote tokens by key.
type VoteMap2<COMMITMENT, PK, SIG> = HashMap<COMMITMENT, (U256, BTreeMap<PK, (SIG, COMMITMENT)>)>;

/// Accumulator for light client state update vote
#[allow(clippy::type_complexity)]
pub struct LightClientStateUpdateVoteAccumulator<TYPES: NodeType> {
    pub vote_outcomes: HashMap<
        (LightClientState, StakeTableState, FixedBytes<32>),
        (
            U256,
            HashMap<
                TYPES::StateSignatureKey,
                (
                    <TYPES::StateSignatureKey as StateSignatureKey>::StateSignature, // LCV3 signature
                    <TYPES::StateSignatureKey as StateSignatureKey>::StateSignature, // LCV2 signature
                ),
            >,
        ),
    >,

    pub upgrade_lock: UpgradeLock<TYPES>,
}

impl<TYPES: NodeType> LightClientStateUpdateVoteAccumulator<TYPES> {
    /// Add a vote to the total accumulated votes for the given epoch.
    /// Returns the accumulator or the certificate if we
    /// have accumulated enough votes to exceed the threshold for creating a certificate.
    pub fn accumulate(
        &mut self,
        key: &TYPES::SignatureKey,
        vote: &LightClientStateUpdateVote2<TYPES>,
        membership: &EpochMembership<TYPES>,
    ) -> Option<LightClientStateUpdateCertificateV2<TYPES>> {
        let epoch = membership.epoch();
        let threshold = membership.success_threshold();
        let PeerConfig {
            stake_table_entry,
            state_ver_key,
            ..
        } = membership.stake(key)?;

        if !<TYPES::StateSignatureKey as LCV2StateSignatureKey>::verify_state_sig(
            &state_ver_key,
            &vote.v2_signature,
            &vote.light_client_state,
            &vote.next_stake_table_state,
        ) {
            error!("Invalid light client state update vote {vote:?}");
            return None;
        }
        // only verify the new state signature on the new version
        if self
            .upgrade_lock
            .proposal2_version(ViewNumber::new(vote.light_client_state.view_number))
            && !<TYPES::StateSignatureKey as LCV3StateSignatureKey>::verify_state_sig(
                &state_ver_key,
                &vote.signature,
                vote.signed_state_digest,
            )
        {
            error!("Invalid light client state update vote {vote:?}");
            return None;
        }
        let (total_stake_casted, vote_map) = self
            .vote_outcomes
            .entry((
                vote.light_client_state,
                vote.next_stake_table_state,
                vote.auth_root,
            ))
            .or_insert_with(|| (U256::from(0), HashMap::new()));

        // Check for duplicate vote
        if vote_map.contains_key(&state_ver_key) {
            tracing::warn!("Duplicate vote (key: {key:?}, vote: {vote:?})");
            return None;
        }

        *total_stake_casted += stake_table_entry.stake();
        vote_map.insert(
            state_ver_key.clone(),
            (vote.signature.clone(), vote.v2_signature.clone()),
        );

        if *total_stake_casted >= threshold {
            return Some(LightClientStateUpdateCertificateV2 {
                epoch,
                light_client_state: vote.light_client_state,
                next_stake_table_state: vote.next_stake_table_state,
                signatures: Vec::from_iter(
                    vote_map
                        .iter()
                        .map(|(k, (v3, v2))| (k.clone(), v3.clone(), v2.clone())),
                ),
                auth_root: vote.auth_root,
            });
        }
        None
    }
}
