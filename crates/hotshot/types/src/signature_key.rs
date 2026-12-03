// Copyright (c) 2021-2024 Espresso Systems (espressosys.com)
// This file is part of the HotShot repository.

// You should have received a copy of the MIT License
// along with the HotShot repository. If not, see <https://mit-license.org/>.

//! Types and structs for the hotshot signature keys

use std::collections::BTreeMap;

use alloy_primitives::U256;
use ark_serialize::SerializationError;
use bincode::Options;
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
    light_client::{CircuitField, LightClientState, StakeTableState},
    qc::{BitVectorQc, QcParams},
    stake_table::StakeTableEntry,
    traits::{
        qc::QuorumCertificateScheme,
        scheme::{Scheme, StakeTable},
        signature_key::{
            BuilderSignatureKey, LCV1StateSignatureKey, LCV2StateSignatureKey,
            LCV3StateSignatureKey, PrivateSignatureKey, SchemeId, SignatureKey, StateSignatureKey,
        },
    },
    utils::bincode_opts,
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

/// BLS over BN254 as a [`Scheme`].
///
/// An aggregate is one curve point and the signer bits, checked by [`BitVectorQc`].
#[derive(Clone, Copy, Debug)]
pub struct Bls;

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

impl SignatureKey for BLSPubKey {
    type PrivateKey = BLSPrivKey;
    type StakeTableEntry = StakeTableEntry<VerKey>;
    type QcParams<'a> = QcParams<
        'a,
        BLSPubKey,
        <BLSOverBN254CurveSignatureScheme as SignatureScheme>::PublicParameter,
    >;
    type PureAssembledSignatureType =
        <BLSOverBN254CurveSignatureScheme as SignatureScheme>::Signature;
    type VerificationKeyType = Self;
    type QcType = (Self::PureAssembledSignatureType, BitVec);
    type SignError = SignatureError;

    #[instrument(skip(self))]
    fn validate(&self, signature: &Self::PureAssembledSignatureType, data: &[u8]) -> bool {
        // This is the validation for QC partial signature before append().
        BLSOverBN254CurveSignatureScheme::verify(&(), self, data, signature).is_ok()
    }

    fn scheme(&self) -> SchemeId {
        SchemeId::Bls
    }

    fn sign(
        sk: &Self::PrivateKey,
        data: &[u8],
    ) -> Result<Self::PureAssembledSignatureType, Self::SignError> {
        BitVectorQc::<BLSOverBN254CurveSignatureScheme>::sign(
            &(),
            sk,
            data,
            &mut rand::thread_rng(),
        )
    }

    fn from_private(private_key: &Self::PrivateKey) -> Self {
        BLSPubKey::from(private_key)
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
        (kp.ver_key(), kp.sign_key_ref().clone())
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
        let msg = GenericArray::from_slice(data);
        BitVectorQc::<BLSOverBN254CurveSignatureScheme>::check(real_qc_pp, msg, qc).map(|_| ())
    }

    fn signers(
        real_qc_pp: &Self::QcParams<'_>,
        qc: &Self::QcType,
    ) -> Result<Vec<Self>, SignatureError> {
        BitVectorQc::<BLSOverBN254CurveSignatureScheme>::signers(real_qc_pp, qc)
    }

    fn signer_bits((_, signers): &Self::QcType) -> &BitSlice {
        signers
    }

    fn commitment_bytes((signature, signers): &Self::QcType) -> Vec<u8> {
        let mut bytes = vec![];
        bytes.extend("Yes".as_bytes());

        let signers_bytes = bincode_opts()
            .serialize(&signers.as_bitslice())
            .expect("This serialization shouldn't be able to fail");
        bytes.extend("bitvec proof".as_bytes());
        bytes.extend(signers_bytes.as_slice());
        let signature_bytes = bincode_opts()
            .serialize(signature)
            .expect("This serialization shouldn't be able to fail");
        bytes.extend("aggregated signature".as_bytes());
        bytes.extend(signature_bytes.as_slice());
        bytes
    }

    fn assemble(
        real_qc_pp: &Self::QcParams<'_>,
        signatures: &BTreeMap<usize, Self::PureAssembledSignatureType>,
    ) -> Result<Self::QcType, SignatureError> {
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

    fn genesis_proposer_pk() -> Self {
        let kp = KeyPair::generate(&mut ChaCha20Rng::from_seed([0u8; 32]));
        kp.ver_key()
    }

    fn to_verification_key(&self) -> Self::VerificationKeyType {
        *self
    }
}

impl Scheme for Bls {
    type Aggregate = (BLSSignature, BitVec);
    type AggregateError = SignatureError;
    type Error = SignatureError;
    type PublicKey = BLSPubKey;
    type SecretKey = BLSPrivKey;
    type Signature = BLSSignature;
    type StakeEntry = StakeTableEntry<BLSPubKey>;

    fn sign(key: &BLSPrivKey, message: &[u8]) -> Result<BLSSignature, SignatureError> {
        BitVectorQc::<BLSOverBN254CurveSignatureScheme>::sign(
            &(),
            key,
            message,
            &mut rand::thread_rng(),
        )
    }

    fn verify(
        key: &BLSPubKey,
        message: &[u8],
        signature: &BLSSignature,
    ) -> Result<(), SignatureError> {
        BLSOverBN254CurveSignatureScheme::verify(&(), key, message, signature)
    }

    fn stake_entry(key: BLSPubKey, stake: U256) -> StakeTableEntry<BLSPubKey> {
        StakeTableEntry {
            stake_key: key,
            stake_amount: stake,
        }
    }

    fn aggregate(
        table: &StakeTable<'_, Self>,
        signatures: BTreeMap<usize, BLSSignature>,
    ) -> Result<Self::Aggregate, SignatureError> {
        let entries = table.entries.len();
        let mut signers = bitvec![0; entries];
        for &index in signatures.keys() {
            if index >= entries {
                return Err(SignatureError::ParameterError(format!(
                    "signer index {index} is outside the stake table of {entries} entries"
                )));
            }
            signers.set(index, true);
        }
        let signatures: Vec<_> = signatures.into_values().collect();
        BitVectorQc::<BLSOverBN254CurveSignatureScheme>::assemble(
            &qc_params(table),
            &signers,
            &signatures,
        )
    }

    /// The message must be 32 bytes, which is what [`BitVectorQc`] checks a certificate over.
    fn verify_aggregate(
        table: &StakeTable<'_, Self>,
        message: &[u8],
        aggregate: &Self::Aggregate,
    ) -> Result<U256, SignatureError> {
        let message = GenericArray::try_from_slice(message).map_err(|_| {
            SignatureError::ParameterError(format!(
                "a BLS certificate signs a message of 32 bytes, got {}",
                message.len()
            ))
        })?;
        BitVectorQc::<BLSOverBN254CurveSignatureScheme>::check(
            &qc_params(table),
            message,
            aggregate,
        )
    }

    fn signer_bits(aggregate: &Self::Aggregate) -> &BitSlice {
        <BLSPubKey as SignatureKey>::signer_bits(aggregate)
    }

    fn commitment_bytes(aggregate: &Self::Aggregate) -> Vec<u8> {
        <BLSPubKey as SignatureKey>::commitment_bytes(aggregate)
    }
}

fn qc_params<'a>(table: &StakeTable<'a, Bls>) -> QcParams<'a, BLSPubKey, BLSPublicParam> {
    QcParams {
        stake_entries: table.entries,
        threshold: table.threshold,
        agg_sig_pp: (),
    }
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
    use jf_signature::{
        SignatureError,
        bls_over_bn254::{BLSOverBN254CurveSignatureScheme, KeyPair},
    };

    use super::{BLSPrivKey, BLSPubKey, Bls};
    use crate::{
        qc::BitVectorQc,
        stake_table::StakeTableEntry,
        traits::{
            qc::QuorumCertificateScheme,
            scheme::{Scheme, StakeTable},
            signature_key::SignatureKey,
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
        let result = BLSPubKey::signers(&qc_pp, &qc).unwrap();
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
        outside.insert(entries.len(), BLSPubKey::sign(&keys[2], &MSG).unwrap());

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

    const MSG: [u8; 32] = [55; 32];

    /// The private keys and unit-stake entries of three members, in stake table order.
    fn committee_of_three() -> (Vec<BLSPrivKey>, Vec<StakeTableEntry<BLSPubKey>>) {
        (0..3)
            .map(|index| {
                let (key, private_key) = BLSPubKey::generated_from_seed_indexed([0; 32], index);
                (private_key, key.stake_table_entry(U256::from(1u8)))
            })
            .unzip()
    }

    /// The signatures over [`MSG`] of the members at `signers`, by stake table index.
    fn signatures(
        keys: &[BLSPrivKey],
        signers: &[usize],
    ) -> BTreeMap<usize, <BLSPubKey as SignatureKey>::PureAssembledSignatureType> {
        signers
            .iter()
            .map(|&index| (index, BLSPubKey::sign(&keys[index], &MSG).unwrap()))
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
        let result = BLSPubKey::signers(&qc_pp, &qc_bad);
        assert!(result.is_err());
    }

    /// The `Scheme` impl is another way into the same BLS code: it gives the signature, the
    /// certificate, its signer bits and its commitment bytes that the `SignatureKey` impl gives,
    /// and each side accepts the other's.
    #[test]
    fn scheme_matches_the_signature_key_impl() {
        let message = [7u8; 32];
        let (keys, secrets): (Vec<_>, Vec<_>) = (0..3)
            .map(|i| BLSPubKey::generated_from_seed_indexed([0u8; 32], i))
            .unzip();
        let entries: Vec<_> = keys
            .iter()
            .map(|key| key.stake_table_entry(U256::from(1u8)))
            .collect();
        let table = StakeTable::<Bls> {
            entries: &entries,
            threshold: U256::from(2u8),
        };
        let qc_pp = BLSPubKey::public_parameter(&entries, U256::from(2u8));
        let signers = bitvec![1, 0, 1];

        let signatures: Vec<_> = [0, 2]
            .map(|i| <Bls as Scheme>::sign(&secrets[i], &message).unwrap())
            .into();
        for (signature, i) in signatures.iter().zip([0, 2]) {
            assert_eq!(signature, &BLSPubKey::sign(&secrets[i], &message).unwrap());
            assert!(keys[i].validate(signature, &message));
        }
        assert_eq!(
            entries[0],
            <Bls as Scheme>::stake_entry(keys[0], U256::from(1u8))
        );

        let by_index: BTreeMap<_, _> = [0, 2].into_iter().zip(signatures.clone()).collect();
        let aggregate = <Bls as Scheme>::aggregate(&table, by_index.clone()).unwrap();
        assert_eq!(aggregate, BLSPubKey::assemble(&qc_pp, &by_index).unwrap());
        BLSPubKey::check(&qc_pp, &message, &aggregate).unwrap();
        let stake = <Bls as Scheme>::verify_aggregate(&table, &message, &aggregate).unwrap();
        assert_eq!(stake, U256::from(2u8));

        assert_eq!(<Bls as Scheme>::signer_bits(&aggregate), signers);
        assert_eq!(
            <Bls as Scheme>::signer_bits(&aggregate),
            BLSPubKey::signer_bits(&aggregate)
        );
        assert_eq!(
            <Bls as Scheme>::commitment_bytes(&aggregate),
            BLSPubKey::commitment_bytes(&aggregate)
        );
    }

    /// `BitVectorQc` checks a certificate over 32 bytes and panics on a slice of another length,
    /// so the `Scheme` impl turns that into an error first.
    #[test]
    fn scheme_rejects_an_aggregate_message_of_another_length() {
        let message = [7u8; 32];
        let (key, secret) = BLSPubKey::generated_from_seed_indexed([0u8; 32], 0);
        let entries = [key.stake_table_entry(U256::from(1u8))];
        let table = StakeTable::<Bls> {
            entries: &entries,
            threshold: U256::from(1u8),
        };
        let signature = <Bls as Scheme>::sign(&secret, &message).unwrap();
        let aggregate =
            <Bls as Scheme>::aggregate(&table, BTreeMap::from([(0, signature)])).unwrap();
        <Bls as Scheme>::verify_aggregate(&table, &message, &aggregate).unwrap();

        for len in [0, 31, 33] {
            let result = <Bls as Scheme>::verify_aggregate(&table, &vec![7u8; len], &aggregate);
            assert!(
                matches!(result, Err(SignatureError::ParameterError(_))),
                "length {len}: {result:?}"
            );
        }
    }
}
