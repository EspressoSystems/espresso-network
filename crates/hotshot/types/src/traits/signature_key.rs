// Copyright (c) 2021-2024 Espresso Systems (espressosys.com)
// This file is part of the HotShot repository.

// You should have received a copy of the MIT License
// along with the HotShot repository. If not, see <https://mit-license.org/>.

//! Minimal compatibility over public key signatures

// data is serialized as big-endian for signing purposes
#![forbid(clippy::little_endian_bytes)]

use std::{
    collections::BTreeMap,
    fmt::{Debug, Display},
    hash::Hash,
};

use alloy_primitives::U256;
use ark_serialize::SerializationError;
use bitvec::prelude::*;
use jf_signature::SignatureError;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tagged_base64::{TaggedBase64, Tb64Error};

use super::EncodeBytes;
use crate::{
    data::VidCommitment,
    light_client::{CircuitField, LightClientState, StakeTableState, ToFieldsLightClientCompat},
    slh_dsa::{CertificateError, SignaturesDigest, StrippedSignatures},
};

/// The signature scheme of a consensus key.
///
/// A stake table holds keys of one scheme, and an epoch signs with the scheme of
/// its stake table.
///
/// Stored stake tables record it by variant index, so new variants go at the end.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SchemeId {
    /// BLS over BN254.
    Bls,
    /// SLH-DSA (FIPS 205).
    SlhDsa,
}

/// Type representing stake table entries in a `StakeTable`
pub trait StakeTableEntryType<K> {
    /// Get the stake value
    fn stake(&self) -> U256;
    /// Get the public key
    fn public_key(&self) -> K;
}

/// Trait for abstracting private signature key
pub trait PrivateSignatureKey:
    Send + Sync + Sized + Clone + Debug + Eq + Hash + for<'a> TryFrom<&'a TaggedBase64>
{
    /// Serialize the private key into bytes
    fn to_bytes(&self) -> Vec<u8>;

    /// Deserialize the private key from bytes
    /// # Errors
    /// If deserialization fails.
    fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self>;

    /// Serialize the private key into TaggedBase64 blob.
    /// # Errors
    /// If serialization fails.
    fn to_tagged_base64(&self) -> Result<TaggedBase64, Tb64Error>;
}

/// Trait for abstracting public key signatures
/// Self is the public key type
pub trait SignatureKey:
    Send
    + Sync
    + Clone
    + Sized
    + Debug
    + Hash
    + Serialize
    + for<'a> Deserialize<'a>
    + PartialEq
    + Eq
    + PartialOrd
    + Ord
    + Display
    + ToFieldsLightClientCompat
    + for<'a> TryFrom<&'a TaggedBase64>
    + Into<TaggedBase64>
{
    /// The private key type for this signature algorithm
    type PrivateKey: PrivateSignatureKey;
    /// The type of the entry that contain both public key and stake value
    type StakeTableEntry: StakeTableEntryType<Self>
        + Send
        + Sync
        + Sized
        + Clone
        + Debug
        + Hash
        + Eq
        + Serialize
        + for<'a> Deserialize<'a>;
    /// The verification key type
    type VerificationKeyType: Debug
        + Hash
        + Clone
        + Send
        + Sync
        + for<'a> Deserialize<'a>
        + Serialize
        + PartialEq
        + Eq;
    /// The type of the quorum certificate parameters used for assembled signature
    type QcParams<'a>: Send + Sync + Sized + Clone + Debug + Hash;
    /// The type of the assembled signature, without `BitVec`
    type PureAssembledSignatureType: Send
        + Sync
        + Sized
        + Clone
        + Debug
        + Hash
        + PartialEq
        + Eq
        + Serialize
        + for<'a> Deserialize<'a>
        + Into<TaggedBase64>
        + for<'a> TryFrom<&'a TaggedBase64>;
    /// The type of the assembled qc: assembled signature + `BitVec`
    type QcType: Send
        + Sync
        + Sized
        + Clone
        + Debug
        + Hash
        + PartialEq
        + Eq
        + Serialize
        + for<'a> Deserialize<'a>;

    /// Type of error that can occur when signing data
    type SignError: std::error::Error + Send + Sync;

    // Signature type represented as a vec/slice of bytes to let the implementer handle the nuances
    // of serialization, to avoid Cryptographic pitfalls
    /// Validate a signature
    fn validate(&self, signature: &Self::PureAssembledSignatureType, data: &[u8]) -> bool;

    /// The signature scheme this key verifies.
    fn scheme(&self) -> SchemeId;

    /// Sign `data` with the secret of `scheme` in `private_key`.
    /// # Errors
    /// If `private_key` holds no secret of `scheme`, or cannot sign the data.
    fn sign(
        private_key: &Self::PrivateKey,
        data: &[u8],
        scheme: SchemeId,
    ) -> Result<Self::PureAssembledSignatureType, Self::SignError>;

    /// The placeholder that a request named by an SLH-DSA key, and a record stored in an SLH-DSA
    /// epoch, carry instead of a signature. No key validates it.
    fn placeholder_signature() -> Self::PureAssembledSignatureType;

    /// Whether `signature` is the placeholder of [`SignatureKey::placeholder_signature`].
    fn is_placeholder(signature: &Self::PureAssembledSignatureType) -> bool;

    /// Sign `data` with both the BLS and the SLH-DSA secret of `private_key`, as a vote for an
    /// upgrade to the signing version is signed.
    ///
    /// # Errors
    /// If `private_key` holds no SLH-DSA secret, or the key type has no dual form.
    fn sign_dual(
        private_key: &Self::PrivateKey,
        data: &[u8],
    ) -> Result<Self::PureAssembledSignatureType, Self::SignError>;

    /// Whether `signature` is a dual signature over `data` whose BLS half verifies under `self`,
    /// a BLS key, and whose SLH-DSA half verifies under `registered`, the SLH-DSA key registered
    /// for the same validator.
    ///
    /// [`SignatureKey::validate`] accepts no dual signature, so this is the only way one counts.
    fn validate_dual(
        &self,
        registered: &Self,
        signature: &Self::PureAssembledSignatureType,
        data: &[u8],
    ) -> bool;

    /// Check a dual certificate over `data`: its BLS aggregate and the stake of its signers
    /// against `real_qc_pp`, a BLS stake table, and the SLH-DSA signature of each signer against
    /// the key `registered` holds at the signer's index.
    ///
    /// `registered` has one entry per stake table entry, `None` where a validator registered no
    /// SLH-DSA key. [`SignatureKey::check`] accepts no dual certificate.
    ///
    /// # Errors
    /// If `qc` is not a dual certificate, the table is not a BLS table, `registered` does not fit
    /// the table, the stake is below the threshold, a signer has no registered key, or a
    /// signature does not verify.
    fn check_dual(
        real_qc_pp: &Self::QcParams<'_>,
        registered: &[Option<Self>],
        data: &[u8],
        qc: &Self::QcType,
    ) -> Result<(), SignatureError>;

    /// Produce a public key from a private key
    fn from_private(private_key: &Self::PrivateKey) -> Self;

    /// The public key of `scheme` for `private_key`, or `None` if the private key
    /// holds no secret of that scheme.
    fn from_private_for(private_key: &Self::PrivateKey, scheme: SchemeId) -> Option<Self>;
    /// Serialize a public key to bytes
    fn to_bytes(&self) -> Vec<u8>;
    /// Deserialize a public key from bytes
    /// # Errors
    ///
    /// Will return `Err` if deserialization fails
    fn from_bytes(bytes: &[u8]) -> Result<Self, SerializationError>;

    /// Generate a new key pair
    fn generated_from_seed_indexed(seed: [u8; 32], index: u64) -> (Self, Self::PrivateKey);

    /// get the stake table entry from the public key and stake value
    fn stake_table_entry(&self, stake: U256) -> Self::StakeTableEntry;

    /// only get the public key from the stake table entry
    fn public_key(entry: &Self::StakeTableEntry) -> Self;

    /// get the public parameter for the assembled signature checking
    fn public_parameter(
        stake_entries: &[Self::StakeTableEntry],
        threshold: U256,
    ) -> Self::QcParams<'_>;

    /// check the quorum certificate for the assembled signature, returning `Ok(())` if it is valid.
    ///
    /// # Errors
    /// Returns an error if the signature key fails to validate
    fn check(
        real_qc_pp: &Self::QcParams<'_>,
        data: &[u8],
        qc: &Self::QcType,
    ) -> Result<(), SignatureError>;

    /// Get the list of signers given a qc.
    ///
    /// # Errors
    /// Returns an error if the inputs mismatch (e.g. wrong verifier parameter or original message).
    fn signers(
        real_qc_pp: &Self::QcParams<'_>,
        qc: &Self::QcType,
    ) -> Result<Vec<Self::VerificationKeyType>, SignatureError>;

    /// Which stake table entries signed `qc`, one bit per entry.
    fn signer_bits(qc: &Self::QcType) -> &BitSlice;

    /// The bytes a certificate commitment covers for `qc`.
    ///
    /// They reach every leaf commitment, so they are a consensus rule and must not change for a
    /// certificate that already exists.
    ///
    /// Each commitment of a certificate copies and hashes them. A scheme whose certificate is
    /// large returns a digest of its signatures here, not the signatures.
    fn commitment_bytes(qc: &Self::QcType) -> Vec<u8>;

    /// The scheme of the stake table whose members signed `qc`: BLS for a dual certificate.
    fn qc_scheme(qc: &Self::QcType) -> SchemeId;

    /// Whether `qc` is in digest form: it holds no signatures, and passes no check.
    fn is_digest_form(qc: &Self::QcType) -> bool;

    /// Turns `qc` into its digest form and returns the signatures it had, joined end to end. A
    /// certificate that has no digest form, or is in it, stays as it is.
    fn strip_signatures(qc: &mut Self::QcType) -> Option<(SignaturesDigest, Vec<u8>)>;

    /// Turns the digest form `qc` back into the certificate, if `signatures` has its signatures.
    ///
    /// # Errors
    /// If the signatures under its digest are not the ones the certificate had.
    fn restore_signatures(
        qc: &mut Self::QcType,
        signatures: &StrippedSignatures,
    ) -> Result<(), CertificateError>;

    /// Assemble a certificate from `signatures`, each under its signer's index in the stake
    /// table of `real_qc_pp`.
    ///
    /// A scheme that does not aggregate lists its signatures in index order, and a verifier
    /// pairs each one with the key at its index. Taking them by index leaves no order for a
    /// caller to get wrong.
    ///
    /// # Errors
    /// Every implementation returns an error if an index is outside the stake table, or if the
    /// stake of the signers is below the threshold of `real_qc_pp`. Signers that are not a
    /// quorum on their own, as one group of a `TimeoutCertificate3` is, are assembled with
    /// parameters built for a zero threshold.
    fn assemble(
        real_qc_pp: &Self::QcParams<'_>,
        signatures: &BTreeMap<usize, Self::PureAssembledSignatureType>,
    ) -> Result<Self::QcType, SignatureError>;

    /// generates the genesis public key. Meant to be dummy/filler
    #[must_use]
    fn genesis_proposer_pk() -> Self;

    /// convert the public key to verification key
    fn to_verification_key(&self) -> Self::VerificationKeyType;
}

/// Builder Signature Key trait with minimal requirements
pub trait BuilderSignatureKey:
    Send
    + Sync
    + Clone
    + Sized
    + Debug
    + Hash
    + Serialize
    + DeserializeOwned
    + PartialEq
    + Eq
    + PartialOrd
    + Ord
    + Display
{
    /// The type of the keys builder would use to sign its messages
    type BuilderPrivateKey: PrivateSignatureKey;

    /// The type of the signature builder would use to sign its messages
    type BuilderSignature: Send
        + Sync
        + Sized
        + Clone
        + Debug
        + Eq
        + Serialize
        + for<'a> Deserialize<'a>
        + Hash;

    /// Type of error that can occur when signing data
    type SignError: std::error::Error + Send + Sync;

    /// validate the message with the builder's public key
    fn validate_builder_signature(&self, signature: &Self::BuilderSignature, data: &[u8]) -> bool;

    /// validate signature over sequencing fee information
    /// with the builder's public key
    fn validate_fee_signature<Metadata: EncodeBytes>(
        &self,
        signature: &Self::BuilderSignature,
        fee_amount: u64,
        metadata: &Metadata,
    ) -> bool {
        self.validate_builder_signature(signature, &aggregate_fee_data(fee_amount, metadata))
    }

    /// validate signature over sequencing fee information
    /// with the builder's public key, including vid commitment
    fn validate_fee_signature_with_vid_commitment<Metadata: EncodeBytes>(
        &self,
        signature: &Self::BuilderSignature,
        fee_amount: u64,
        metadata: &Metadata,
        vid_commitment: &VidCommitment,
    ) -> bool {
        self.validate_builder_signature(
            signature,
            &aggregate_fee_data_with_vid_commitment(fee_amount, metadata, vid_commitment),
        )
    }

    /// sign the message with the builder's private key
    /// # Errors
    /// If unable to sign the data with the key
    fn sign_builder_message(
        private_key: &Self::BuilderPrivateKey,
        data: &[u8],
    ) -> Result<Self::BuilderSignature, Self::SignError>;

    /// sign sequencing fee offer
    /// # Errors
    /// If unable to sign the data with the key
    fn sign_fee<Metadata: EncodeBytes>(
        private_key: &Self::BuilderPrivateKey,
        fee_amount: u64,
        metadata: &Metadata,
    ) -> Result<Self::BuilderSignature, Self::SignError> {
        Self::sign_builder_message(private_key, &aggregate_fee_data(fee_amount, metadata))
    }

    /// Generate a new key pair
    fn generated_from_seed_indexed(seed: [u8; 32], index: u64) -> (Self, Self::BuilderPrivateKey);
}

/// Aggregate all inputs used for signature over fee data
fn aggregate_fee_data<Metadata: EncodeBytes>(fee_amount: u64, metadata: &Metadata) -> Vec<u8> {
    let mut fee_info = Vec::new();

    fee_info.extend_from_slice(fee_amount.to_be_bytes().as_ref());
    fee_info.extend_from_slice(metadata.encode().as_ref());

    fee_info
}

/// Aggregate all inputs used for signature over fee data, including the vid commitment
fn aggregate_fee_data_with_vid_commitment<Metadata: EncodeBytes>(
    fee_amount: u64,
    metadata: &Metadata,
    vid_commitment: &VidCommitment,
) -> Vec<u8> {
    let mut fee_info = Vec::new();

    fee_info.extend_from_slice(fee_amount.to_be_bytes().as_ref());
    fee_info.extend_from_slice(metadata.encode().as_ref());
    fee_info.extend_from_slice(vid_commitment.as_ref());

    fee_info
}

/// Light client state signature key with minimal requirements
pub trait StateSignatureKey:
    Send
    + Sync
    + Clone
    + Sized
    + Debug
    + Hash
    + Serialize
    + for<'a> Deserialize<'a>
    + PartialEq
    + Eq
    + Display
    + Default
    + ToFieldsLightClientCompat
    + for<'a> TryFrom<&'a TaggedBase64>
    + Into<TaggedBase64>
{
    /// The private key type
    type StatePrivateKey: PrivateSignatureKey;

    /// The type of the signature
    type StateSignature: Send
        + Sync
        + Sized
        + Clone
        + Debug
        + Eq
        + Serialize
        + for<'a> Deserialize<'a>
        + Hash;

    /// Type of error that can occur when signing data
    type SignError: std::error::Error + Send + Sync;

    /// Generate a new key pair
    fn generated_from_seed_indexed(seed: [u8; 32], index: u64) -> (Self, Self::StatePrivateKey);
}

/// Light client V1 signature key functions. The replicas only sign the light client state.
pub trait LCV1StateSignatureKey: StateSignatureKey {
    /// Sign the state for legacy light client
    fn sign_state(
        private_key: &Self::StatePrivateKey,
        light_client_state: &LightClientState,
    ) -> Result<Self::StateSignature, Self::SignError>;

    /// Verify the state signature for legacy light client
    fn verify_state_sig(
        &self,
        signature: &Self::StateSignature,
        light_client_state: &LightClientState,
    ) -> bool;
}

/// Light client V2 signature key functions. The replicas sign the light client state and stake table state for the next update.
pub trait LCV2StateSignatureKey: StateSignatureKey {
    /// Sign the light client state
    fn sign_state(
        private_key: &Self::StatePrivateKey,
        light_client_state: &LightClientState,
        next_stake_table_state: &StakeTableState,
    ) -> Result<Self::StateSignature, Self::SignError>;

    /// Verify the light client state signature
    fn verify_state_sig(
        &self,
        signature: &Self::StateSignature,
        light_client_state: &LightClientState,
        next_stake_table_state: &StakeTableState,
    ) -> bool;
}

/// Light client V3 signature key functions. The replicas sign a keccak256 hash of ABI encodings of the light client state,
/// next stake table state, and the auth root.
pub trait LCV3StateSignatureKey: StateSignatureKey {
    /// Sign the light client state
    /// The input `msg` should be the keccak256 hash of ABI encodings of the light client state,
    /// next stake table state, and the auth root.
    fn sign_state(
        private_key: &Self::StatePrivateKey,
        msg: CircuitField,
    ) -> Result<Self::StateSignature, Self::SignError>;

    /// Verify the light client state signature
    /// The input `msg` should be the keccak256 hash of ABI encodings of the light client state,
    /// next stake table state, and the auth root.
    fn verify_state_sig(&self, signature: &Self::StateSignature, msg: CircuitField) -> bool;
}
