// Copyright (c) 2021-2024 Espresso Systems (espressosys.com)
// This file is part of the HotShot repository.

// You should have received a copy of the MIT License
// along with the HotShot repository. If not, see <https://mit-license.org/>.

//! Types and structs for the hotshot signature keys

use std::collections::BTreeMap;

use alloy_primitives::U256;
use ark_serialize::SerializationError;
use bitvec::{bitvec, slice::BitSlice, vec::BitVec};
use generic_array::GenericArray;
use jf_signature::{
    SignatureError, SignatureScheme,
    bls_over_bn254::{BLSOverBN254CurveSignatureScheme, KeyPair, SignKey, VerKey},
};
use rand::SeedableRng;
use rand_chacha::ChaCha20Rng;
use tracing::instrument;

use crate::{
    consensus_signature::{ConsensusPrivKey, ConsensusQc, ConsensusSignature},
    light_client::{CircuitField, LightClientState, StakeTableState},
    qc::{BitVectorQc, QcParams},
    slh_dsa::{CertificateError, SignaturesDigest, StrippedSignatures},
    stake_table::StakeTableEntry,
    traits::{
        qc::QuorumCertificateScheme,
        signature_key::{
            BuilderSignatureKey, LCV1StateSignatureKey, LCV2StateSignatureKey,
            LCV3StateSignatureKey, PrivateSignatureKey, SchemeId, SignatureKey, StateSignatureKey,
        },
    },
};

/// BLS private key used to sign a consensus message
pub type BLSPrivKey = SignKey;
/// BLS public key used to verify a consensus signature
pub type BLSPubKey = VerKey;
/// BLS key pair used to sign and verify a consensus message
pub type BLSKeyPair = KeyPair;
/// Public parameters for BLS signature scheme
pub type BLSPublicParam = ();
/// BLS signature type for consensus votes
pub type BLSSignature = jf_signature::bls_over_bn254::Signature;

impl PrivateSignatureKey for BLSPrivKey {
    fn to_bytes(&self) -> Vec<u8> {
        self.to_bytes()
    }

    fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        Ok(Self::from_bytes(bytes))
    }

    fn to_tagged_base64(&self) -> Result<tagged_base64::TaggedBase64, tagged_base64::Tb64Error> {
        self.to_tagged_base64()
    }
}

/// A BLS key verifies only the BLS forms of the consensus signature and certificate, and signs
/// only with the BLS secret of its private key.
impl SignatureKey for BLSPubKey {
    type PrivateKey = ConsensusPrivKey;
    type StakeTableEntry = StakeTableEntry<VerKey>;
    type QcParams<'a> = QcParams<
        'a,
        BLSPubKey,
        <BLSOverBN254CurveSignatureScheme as SignatureScheme>::PublicParameter,
    >;
    type PureAssembledSignatureType = ConsensusSignature;
    type VerificationKeyType = Self;
    type QcType = ConsensusQc;
    type SignError = SignatureError;

    #[instrument(skip(self))]
    fn validate(&self, signature: &Self::PureAssembledSignatureType, data: &[u8]) -> bool {
        match signature {
            // This is the validation for QC partial signature before append().
            ConsensusSignature::Bls(signature) => verify_bls(self, data, signature),
            ConsensusSignature::SlhDsa(_)
            | ConsensusSignature::Dual(..)
            | ConsensusSignature::Placeholder => false,
        }
    }

    fn scheme(&self) -> SchemeId {
        SchemeId::Bls
    }

    fn placeholder_signature() -> Self::PureAssembledSignatureType {
        ConsensusSignature::Placeholder
    }

    fn is_placeholder(signature: &Self::PureAssembledSignatureType) -> bool {
        matches!(signature, ConsensusSignature::Placeholder)
    }

    /// A BLS key has no SLH-DSA form, so it has no dual form either.
    fn sign_dual(
        _private_key: &Self::PrivateKey,
        _data: &[u8],
    ) -> Result<Self::PureAssembledSignatureType, Self::SignError> {
        Err(not_bls("a dual signature"))
    }

    fn validate_dual(
        &self,
        _registered: &Self,
        _signature: &Self::PureAssembledSignatureType,
        _data: &[u8],
    ) -> bool {
        false
    }

    fn check_dual(
        _real_qc_pp: &Self::QcParams<'_>,
        _registered: &[Option<Self>],
        _data: &[u8],
        _qc: &Self::QcType,
    ) -> Result<(), SignatureError> {
        Err(not_bls("a dual certificate"))
    }

    fn sign(
        sk: &Self::PrivateKey,
        data: &[u8],
        scheme: SchemeId,
    ) -> Result<Self::PureAssembledSignatureType, Self::SignError> {
        match scheme {
            SchemeId::Bls => sign_bls(sk.bls(), data).map(ConsensusSignature::Bls),
            SchemeId::SlhDsa => Err(SignatureError::ParameterError(
                "a BLS key signs only with its BLS secret".to_string(),
            )),
        }
    }

    fn from_private(private_key: &Self::PrivateKey) -> Self {
        BLSPubKey::from(private_key.bls())
    }

    fn from_private_for(private_key: &Self::PrivateKey, scheme: SchemeId) -> Option<Self> {
        match scheme {
            SchemeId::Bls => Some(Self::from_private(private_key)),
            SchemeId::SlhDsa => None,
        }
    }

    fn to_bytes(&self) -> Vec<u8> {
        let mut buf = vec![];
        ark_serialize::CanonicalSerialize::serialize_compressed(self, &mut buf)
            .expect("Serialization should not fail.");
        buf
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, SerializationError> {
        ark_serialize::CanonicalDeserialize::deserialize_compressed(bytes)
    }

    fn generated_from_seed_indexed(seed: [u8; 32], index: u64) -> (Self, Self::PrivateKey) {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&seed);
        hasher.update(&index.to_le_bytes());
        let new_seed = *hasher.finalize().as_bytes();
        let kp = KeyPair::generate(&mut ChaCha20Rng::from_seed(new_seed));
        (kp.ver_key(), kp.sign_key_ref().clone().into())
    }

    fn stake_table_entry(&self, stake: U256) -> Self::StakeTableEntry {
        StakeTableEntry {
            stake_key: *self,
            stake_amount: stake,
        }
    }

    fn public_key(entry: &Self::StakeTableEntry) -> Self {
        entry.stake_key
    }

    fn public_parameter(
        stake_entries: &'_ [Self::StakeTableEntry],
        threshold: U256,
    ) -> Self::QcParams<'_> {
        QcParams {
            stake_entries,
            threshold,
            agg_sig_pp: (),
        }
    }

    fn check(
        real_qc_pp: &Self::QcParams<'_>,
        data: &[u8],
        qc: &Self::QcType,
    ) -> Result<(), SignatureError> {
        check_bls(real_qc_pp, data, &bls_pair(qc)?)
    }

    fn signers(
        real_qc_pp: &Self::QcParams<'_>,
        qc: &Self::QcType,
    ) -> Result<Vec<Self>, SignatureError> {
        BitVectorQc::<BLSOverBN254CurveSignatureScheme>::signers(real_qc_pp, &bls_pair(qc)?)
    }

    fn signer_bits(qc: &Self::QcType) -> &BitSlice {
        qc.signer_bits()
    }

    fn commitment_bytes(qc: &Self::QcType) -> Vec<u8> {
        qc.commitment_bytes()
    }

    fn qc_scheme(qc: &Self::QcType) -> SchemeId {
        qc.scheme()
    }

    fn is_digest_form(qc: &Self::QcType) -> bool {
        qc.is_digest_form()
    }

    fn strip_signatures(qc: &mut Self::QcType) -> Option<(SignaturesDigest, Vec<u8>)> {
        qc.strip_signatures()
    }

    fn restore_signatures(
        qc: &mut Self::QcType,
        signatures: &StrippedSignatures,
    ) -> Result<(), CertificateError> {
        qc.restore_signatures(signatures)
    }

    fn assemble(
        real_qc_pp: &Self::QcParams<'_>,
        signatures: &BTreeMap<usize, Self::PureAssembledSignatureType>,
    ) -> Result<Self::QcType, SignatureError> {
        let signatures = signatures
            .iter()
            .map(|(&index, signature)| match signature {
                ConsensusSignature::Bls(signature) => Ok((index, signature.clone())),
                ConsensusSignature::SlhDsa(_) => Err(not_bls("an SLH-DSA signature")),
                ConsensusSignature::Dual(..) => Err(not_bls("a dual signature")),
                ConsensusSignature::Placeholder => Err(not_bls("a placeholder")),
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        assemble_bls(real_qc_pp, &signatures).map(ConsensusQc::from)
    }

    fn genesis_proposer_pk() -> Self {
        let kp = KeyPair::generate(&mut ChaCha20Rng::from_seed([0u8; 32]));
        kp.ver_key()
    }

    fn to_verification_key(&self) -> Self::VerificationKeyType {
        *self
    }
}

/// `private_key`'s BLS signature over `data`.
pub(crate) fn sign_bls(
    private_key: &BLSPrivKey,
    data: &[u8],
) -> Result<BLSSignature, SignatureError> {
    BitVectorQc::<BLSOverBN254CurveSignatureScheme>::sign(
        &(),
        private_key,
        data,
        &mut rand::thread_rng(),
    )
}

/// Checks the BLS certificate `qc`, an aggregate signature and its signer bits, against the stake
/// table and threshold of `real_qc_pp`.
pub(crate) fn check_bls(
    real_qc_pp: &QcParams<'_, BLSPubKey, ()>,
    data: &[u8],
    qc: &(BLSSignature, BitVec),
) -> Result<(), SignatureError> {
    let msg = GenericArray::from_slice(data);
    BitVectorQc::<BLSOverBN254CurveSignatureScheme>::check(real_qc_pp, msg, qc).map(|_| ())
}

/// The BLS certificate of `signatures`, keyed by stake table index: their aggregate and the
/// signer bits.
pub(crate) fn assemble_bls(
    real_qc_pp: &QcParams<'_, BLSPubKey, ()>,
    signatures: &BTreeMap<usize, BLSSignature>,
) -> Result<(BLSSignature, BitVec), SignatureError> {
    let total_nodes = real_qc_pp.stake_entries.len();
    let mut signers = bitvec![0; total_nodes];
    for &index in signatures.keys() {
        if index >= total_nodes {
            return Err(SignatureError::ParameterError(format!(
                "signer index {index} is outside the stake table of {total_nodes} entries"
            )));
        }
        signers.set(index, true);
    }
    let sigs: Vec<_> = signatures.values().cloned().collect();
    BitVectorQc::<BLSOverBN254CurveSignatureScheme>::assemble(real_qc_pp, &signers, &sigs)
}

/// Whether `signature` is `key`'s BLS signature over `data`.
pub(crate) fn verify_bls(key: &BLSPubKey, data: &[u8], signature: &BLSSignature) -> bool {
    BLSOverBN254CurveSignatureScheme::verify(&(), key, data, signature).is_ok()
}

/// The bare pair a BLS certificate is, which the BLS quorum certificate scheme checks.
fn bls_pair(qc: &ConsensusQc) -> Result<(BLSSignature, BitVec), SignatureError> {
    match qc {
        ConsensusQc::Bls(signature, signers) => Ok((signature.clone(), signers.clone())),
        ConsensusQc::SlhDsa(_) => Err(not_bls("an SLH-DSA certificate")),
        ConsensusQc::Dual(..) => Err(not_bls("a dual certificate")),
        ConsensusQc::SlhDsaDigest(_) => Err(not_bls("the digest form of an SLH-DSA certificate")),
    }
}

fn not_bls(what: &str) -> SignatureError {
    SignatureError::ParameterError(format!("a BLS key cannot use {what}"))
}

// Currently implement builder signature key for BLS
// So copy pasta here, but actually Sequencer will implement the same trait for ethereum types
/// Builder signature key
pub type BuilderKey = BLSPubKey;

impl BuilderSignatureKey for BuilderKey {
    type BuilderPrivateKey = BLSPrivKey;
    type BuilderSignature = <BLSOverBN254CurveSignatureScheme as SignatureScheme>::Signature;
    type SignError = SignatureError;

    fn sign_builder_message(
        private_key: &Self::BuilderPrivateKey,
        data: &[u8],
    ) -> Result<Self::BuilderSignature, Self::SignError> {
        BitVectorQc::<BLSOverBN254CurveSignatureScheme>::sign(
            &(),
            private_key,
            data,
            &mut rand::thread_rng(),
        )
    }

    fn validate_builder_signature(&self, signature: &Self::BuilderSignature, data: &[u8]) -> bool {
        BLSOverBN254CurveSignatureScheme::verify(&(), self, data, signature).is_ok()
    }

    fn generated_from_seed_indexed(seed: [u8; 32], index: u64) -> (Self, Self::BuilderPrivateKey) {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&seed);
        hasher.update(&index.to_le_bytes());
        let new_seed = *hasher.finalize().as_bytes();
        let kp = KeyPair::generate(&mut ChaCha20Rng::from_seed(new_seed));
        (kp.ver_key(), kp.sign_key_ref().clone())
    }
}

pub type SchnorrPubKey = jf_signature::schnorr::VerKey<ark_ed_on_bn254::EdwardsConfig>;
pub type SchnorrPrivKey = jf_signature::schnorr::SignKey<ark_ed_on_bn254::Fr>;
pub type SchnorrSignatureScheme =
    jf_signature::schnorr::SchnorrSignatureScheme<ark_ed_on_bn254::EdwardsConfig>;

impl PrivateSignatureKey for SchnorrPrivKey {
    fn to_bytes(&self) -> Vec<u8> {
        self.to_bytes()
    }

    fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        Ok(Self::from_bytes(bytes))
    }

    fn to_tagged_base64(&self) -> Result<tagged_base64::TaggedBase64, tagged_base64::Tb64Error> {
        self.to_tagged_base64()
    }
}

impl StateSignatureKey for SchnorrPubKey {
    type StatePrivateKey = SchnorrPrivKey;

    type StateSignature = jf_signature::schnorr::Signature<ark_ed_on_bn254::EdwardsConfig>;

    type SignError = SignatureError;

    fn generated_from_seed_indexed(seed: [u8; 32], index: u64) -> (Self, Self::StatePrivateKey) {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&seed);
        hasher.update(&index.to_le_bytes());
        let new_seed = *hasher.finalize().as_bytes();
        let kp = jf_signature::schnorr::KeyPair::generate(&mut ChaCha20Rng::from_seed(new_seed));
        (kp.ver_key(), kp.sign_key())
    }
}

impl LCV1StateSignatureKey for SchnorrPubKey {
    fn sign_state(
        sk: &Self::StatePrivateKey,
        light_client_state: &LightClientState,
    ) -> Result<Self::StateSignature, Self::SignError> {
        let state_msg: [_; 3] = light_client_state.into();
        SchnorrSignatureScheme::sign(&(), sk, state_msg, &mut rand::thread_rng())
    }

    fn verify_state_sig(
        &self,
        signature: &Self::StateSignature,
        light_client_state: &LightClientState,
    ) -> bool {
        let state_msg: [_; 3] = light_client_state.into();
        SchnorrSignatureScheme::verify(&(), self, state_msg, signature).is_ok()
    }
}

impl LCV2StateSignatureKey for SchnorrPubKey {
    fn sign_state(
        sk: &Self::StatePrivateKey,
        light_client_state: &LightClientState,
        next_stake_table_state: &StakeTableState,
    ) -> Result<Self::StateSignature, Self::SignError> {
        let mut msg = Vec::with_capacity(7);
        let state_msg: [_; 3] = light_client_state.into();
        msg.extend_from_slice(&state_msg);
        let adv_st_state_msg: [_; 4] = (*next_stake_table_state).into();
        msg.extend_from_slice(&adv_st_state_msg);
        SchnorrSignatureScheme::sign(&(), sk, msg, &mut rand::thread_rng())
    }

    fn verify_state_sig(
        &self,
        signature: &Self::StateSignature,
        light_client_state: &LightClientState,
        next_stake_table_state: &StakeTableState,
    ) -> bool {
        let mut msg = Vec::with_capacity(7);
        let state_msg: [_; 3] = light_client_state.into();
        msg.extend_from_slice(&state_msg);
        let adv_st_state_msg: [_; 4] = (*next_stake_table_state).into();
        msg.extend_from_slice(&adv_st_state_msg);
        SchnorrSignatureScheme::verify(&(), self, msg, signature).is_ok()
    }
}

impl LCV3StateSignatureKey for SchnorrPubKey {
    /// Sign the light client state
    /// The input `msg` should be the keccak256 hash of ABI encodings of the light client state,
    /// next stake table state, and the auth root.
    fn sign_state(
        private_key: &Self::StatePrivateKey,
        msg: CircuitField,
    ) -> Result<Self::StateSignature, Self::SignError> {
        SchnorrSignatureScheme::sign(&(), private_key, [msg], &mut rand::thread_rng())
    }

    /// Verify the light client state signature
    /// The input `msg` should be the keccak256 hash of ABI encodings of the light client state,
    /// next stake table state, and the auth root.
    fn verify_state_sig(&self, signature: &Self::StateSignature, msg: CircuitField) -> bool {
        SchnorrSignatureScheme::verify(&(), self, [msg], signature).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use alloy_primitives::U256;
    use bitvec::prelude::*;
    use jf_signature::bls_over_bn254::{BLSOverBN254CurveSignatureScheme, KeyPair};

    use super::{BLSPubKey, ConsensusPrivKey, ConsensusSignature};
    use crate::{
        qc::BitVectorQc,
        stake_table::StakeTableEntry,
        traits::{
            qc::QuorumCertificateScheme,
            signature_key::{SchemeId, SignatureKey},
        },
    };

    #[test]
    fn test_to_verification_key_is_identity() {
        let mut rng = jf_utils::test_rng();
        let kp = KeyPair::generate(&mut rng);
        let pub_key: BLSPubKey = kp.ver_key();
        // For BLSPubKey, VerificationKeyType = Self, so this should be a copy.
        assert_eq!(pub_key.to_verification_key(), pub_key);
    }

    #[test]
    fn test_bls_signers_correct_keys() {
        let mut rng = jf_utils::test_rng();
        let kp1 = KeyPair::generate(&mut rng);
        let kp2 = KeyPair::generate(&mut rng);
        let kp3 = KeyPair::generate(&mut rng);
        let entries: Vec<StakeTableEntry<BLSPubKey>> = vec![
            StakeTableEntry {
                stake_key: kp1.ver_key(),
                stake_amount: U256::from(1u8),
            },
            StakeTableEntry {
                stake_key: kp2.ver_key(),
                stake_amount: U256::from(1u8),
            },
            StakeTableEntry {
                stake_key: kp3.ver_key(),
                stake_amount: U256::from(1u8),
            },
        ];
        // Use BLSPubKey::public_parameter to create QcParams (threshold = 2, 1 stake each).
        let qc_pp = BLSPubKey::public_parameter(&entries, U256::from(2u8));
        let msg = [55u8; 32];
        let sig1 = BitVectorQc::<BLSOverBN254CurveSignatureScheme>::sign(
            &(),
            kp1.sign_key_ref(),
            msg,
            &mut rng,
        )
        .unwrap();
        let sig2 = BitVectorQc::<BLSOverBN254CurveSignatureScheme>::sign(
            &(),
            kp2.sign_key_ref(),
            msg,
            &mut rng,
        )
        .unwrap();
        // nodes 0 and 1 sign (bitvec [1, 1, 0])
        let signers_bv = bitvec![1, 1, 0];
        let qc = BitVectorQc::<BLSOverBN254CurveSignatureScheme>::assemble(
            &qc_pp,
            signers_bv.as_bitslice(),
            &[sig1, sig2],
        )
        .unwrap();
        let result = BLSPubKey::signers(&qc_pp, &qc.into()).unwrap();
        assert_eq!(result, vec![kp1.ver_key(), kp2.ver_key()]);
    }

    #[test]
    fn test_assemble_sets_the_bit_of_each_signer() {
        let (keys, entries) = committee_of_three();
        let qc_pp = BLSPubKey::public_parameter(&entries, U256::from(2u8));

        let qc = BLSPubKey::assemble(&qc_pp, &signatures(&keys, &[0, 2])).unwrap();

        assert_eq!(BLSPubKey::signer_bits(&qc), bits![1, 0, 1]);
        BLSPubKey::check(&qc_pp, &MSG, &qc).unwrap();
    }

    #[test]
    fn test_assemble_rejects_a_signer_outside_the_stake_table() {
        let (keys, entries) = committee_of_three();
        let qc_pp = BLSPubKey::public_parameter(&entries, U256::from(2u8));
        let mut outside = signatures(&keys, &[0, 1]);
        outside.insert(
            entries.len(),
            BLSPubKey::sign(&keys[2], &MSG, SchemeId::Bls).unwrap(),
        );

        assert!(BLSPubKey::assemble(&qc_pp, &outside).is_err());
    }

    #[test]
    fn test_assemble_rejects_signers_below_the_threshold() {
        let (keys, entries) = committee_of_three();
        let one_signer = signatures(&keys, &[1]);

        let quorum_of_two = BLSPubKey::public_parameter(&entries, U256::from(2u8));
        assert!(BLSPubKey::assemble(&quorum_of_two, &one_signer).is_err());

        let no_threshold = BLSPubKey::public_parameter(&entries, U256::ZERO);
        assert!(BLSPubKey::assemble(&no_threshold, &one_signer).is_ok());
    }

    /// No signers meet a zero threshold, and are still not a certificate.
    #[test]
    fn test_a_certificate_without_signers_is_rejected() {
        let (keys, entries) = committee_of_three();
        let no_threshold = BLSPubKey::public_parameter(&entries, U256::ZERO);

        assert!(BLSPubKey::assemble(&no_threshold, &BTreeMap::new()).is_err());

        let ConsensusSignature::Bls(signature) =
            BLSPubKey::sign(&keys[0], &MSG, SchemeId::Bls).unwrap()
        else {
            panic!("a BLS key signs in the BLS form");
        };
        let empty = (signature, bitvec![0; entries.len()]).into();
        assert!(BLSPubKey::check(&no_threshold, &MSG, &empty).is_err());
    }

    /// A certificate has one signer bit for each entry of its stake table. Its signers hold the
    /// threshold in every table here, so the length is what is rejected.
    #[test]
    fn test_check_rejects_a_stake_table_of_another_length() {
        let (keys, entries) = committee_of_three();
        let qc_pp = BLSPubKey::public_parameter(&entries, U256::from(2u8));
        let qc = BLSPubKey::assemble(&qc_pp, &signatures(&keys, &[0, 1])).unwrap();
        BLSPubKey::check(&qc_pp, &MSG, &qc).unwrap();

        let shorter = BLSPubKey::public_parameter(&entries[..2], U256::from(2u8));
        assert!(BLSPubKey::check(&shorter, &MSG, &qc).is_err());

        let (fourth, _) = BLSPubKey::generated_from_seed_indexed([0; 32], 3);
        let mut longer = entries.clone();
        longer.push(fourth.stake_table_entry(U256::from(1u8)));
        let longer = BLSPubKey::public_parameter(&longer, U256::from(2u8));
        assert!(BLSPubKey::check(&longer, &MSG, &qc).is_err());
    }

    const MSG: [u8; 32] = [55; 32];

    /// The private keys and unit-stake entries of three members, in stake table order.
    fn committee_of_three() -> (Vec<ConsensusPrivKey>, Vec<StakeTableEntry<BLSPubKey>>) {
        (0..3)
            .map(|index| {
                let (key, private_key) = BLSPubKey::generated_from_seed_indexed([0; 32], index);
                (private_key, key.stake_table_entry(U256::from(1u8)))
            })
            .unzip()
    }

    /// The signatures over [`MSG`] of the members at `signers`, by stake table index.
    fn signatures(
        keys: &[ConsensusPrivKey],
        signers: &[usize],
    ) -> BTreeMap<usize, <BLSPubKey as SignatureKey>::PureAssembledSignatureType> {
        signers
            .iter()
            .map(|&index| {
                (
                    index,
                    BLSPubKey::sign(&keys[index], &MSG, SchemeId::Bls).unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn test_bls_signers_bitvec_mismatch() {
        let mut rng = jf_utils::test_rng();
        let kp1 = KeyPair::generate(&mut rng);
        let kp2 = KeyPair::generate(&mut rng);
        let kp3 = KeyPair::generate(&mut rng);
        let entries: Vec<StakeTableEntry<BLSPubKey>> = vec![
            StakeTableEntry {
                stake_key: kp1.ver_key(),
                stake_amount: U256::from(1u8),
            },
            StakeTableEntry {
                stake_key: kp2.ver_key(),
                stake_amount: U256::from(1u8),
            },
            StakeTableEntry {
                stake_key: kp3.ver_key(),
                stake_amount: U256::from(1u8),
            },
        ];
        let qc_pp = BLSPubKey::public_parameter(&entries, U256::from(2u8));

        // Build a QC with a bitvec of length 2 (should be 3).
        let wrong_bv = bitvec![1, 1];
        let sig = BitVectorQc::<BLSOverBN254CurveSignatureScheme>::sign(
            &(),
            kp1.sign_key_ref(),
            [0u8; 32],
            &mut rng,
        )
        .unwrap();
        let qc_bad = (sig, wrong_bv);
        let result = BLSPubKey::signers(&qc_pp, &qc_bad.into());
        assert!(result.is_err());
    }
}
