//! Hybrid signatures: SLH-DSA and Ed448 together, for post-quantum epochs.
//!
//! A hybrid key is an SLH-DSA key of [`ConsensusParameterSet`] and an Ed448 key. A hybrid
//! signature is one signature by each, and it holds only if both verify: SLH-DSA guards against a
//! quantum computer, and Ed448 against a flaw in SLH-DSA or in the young code that implements it.
//!
//! Each half signs [`LABEL`] followed by the message, never the message alone. A half taken out
//! of a hybrid signature is then no signature of the message, so code that accepts one scheme
//! alone under the same key cannot be handed it.
//!
//! Without the `openssl` feature nothing signs, and a hybrid signature does not verify, because
//! its Ed448 half does not.

use std::{
    collections::BTreeMap,
    fmt::{self, Debug, Display},
};

use alloy_primitives::U256;
use ark_ff::{PrimeField, Zero};
use bincode::Options;
use bitvec::{slice::BitSlice, vec::BitVec};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use sha2::{Digest, Sha256};
use tagged_base64::TaggedBase64;

use crate::{
    ed448::{self, Ed448PrivKey, Ed448PubKey, Ed448Signature},
    light_client::{CircuitField, ToFieldsLightClientCompat},
    slh_dsa::{
        self, CertificateError, CertificateParams, ConsensusParameterSet, ParameterSet,
        SlhDsaPrivKey, SlhDsaPubKey, SlhDsaQc, SlhDsaSignature,
    },
    stake_table::StakeTableEntry,
    tagged_bytes::{TagMismatch, tagged, untagged},
    utils::bincode_opts,
};

/// What each half of a hybrid signature signs before the message.
///
/// It names the construction and the SLH-DSA parameter set, so a signature of one never verifies
/// as a signature of another. Like every byte a signature covers, it is a consensus rule.
pub const LABEL: &[u8] = ConsensusParameterSet::HYBRID_LABEL;

/// A hybrid public key: an SLH-DSA key and an Ed448 key.
///
/// It encodes as the SLH-DSA key's bytes, then the Ed448 key's. Any bytes of the right length are
/// a key. Nothing ties a key to a validator until a stake table does.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HybridPubKey {
    slh_dsa: SlhDsaPubKey,
    ed448: Ed448PubKey,
}

/// A hybrid secret key: an SLH-DSA secret and an Ed448 secret.
///
/// It has no encoding of its own: a node loads each secret on its own. Each part zeroes its
/// secret when it is dropped.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct HybridPrivKey {
    slh_dsa: SlhDsaPrivKey,
    ed448: Ed448PrivKey,
}

/// A hybrid signature: an SLH-DSA and an Ed448 signature of [`LABEL`] and one message.
///
/// It encodes as the SLH-DSA signature's bytes, then the Ed448 signature's.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HybridSignature {
    slh_dsa: SlhDsaSignature,
    ed448: Ed448Signature,
}

/// Hybrid signatures of one message by members of a stake table.
///
/// The SLH-DSA halves form an SLH-DSA certificate, which holds the signer bits, and the Ed448
/// halves follow in the order of the set bits. It serializes as the pair of a [`TaggedBase64`]
/// and the signer bits, as an SLH-DSA or a BLS certificate does, so a reader tells the three apart
/// by the tag. The value under the tag is the hybrid signatures joined end to end.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HybridQc {
    slh_dsa: SlhDsaQc,
    ed448: Vec<Ed448Signature>,
    /// SHA-256 of the SLH-DSA certificate's signatures digest, then the Ed448 signatures joined
    /// end to end.
    ///
    /// It is computed once, when the certificate is built, for the reason the SLH-DSA certificate
    /// keeps its own digest: every commitment of the certificate reads it.
    signatures_digest: [u8; 32],
}

/// The stake table a hybrid certificate is assembled for and checked against.
#[derive(Clone, Copy, Debug)]
pub struct HybridQcParams<'a> {
    /// The stake table, in the order of the certificate's signer bits.
    pub entries: &'a [StakeTableEntry<HybridPubKey>],
    /// The stake that the signers must hold together.
    pub threshold: U256,
}

/// Errors from parsing, signing and verifying.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The SLH-DSA half failed.
    #[error(transparent)]
    SlhDsa(#[from] slh_dsa::Error),
    /// The Ed448 half failed.
    #[error(transparent)]
    Ed448(#[from] ed448::Error),
    #[error("a hybrid public key is {expected} bytes, got {actual}")]
    PublicKeyLength { expected: usize, actual: usize },
    #[error("a hybrid signature is {expected} bytes, got {actual}")]
    SignatureLength { expected: usize, actual: usize },
    #[error("expected the tag {expected}, got {actual}")]
    Tag {
        expected: &'static str,
        actual: String,
    },
}

/// Why a hybrid certificate could not be assembled, or does not hold.
#[derive(Debug, thiserror::Error)]
pub enum HybridQcError {
    /// The signer bits, the stake, the number of signatures, or an SLH-DSA half.
    #[error(transparent)]
    Certificate(#[from] CertificateError),
    #[error("the Ed448 signature of stake table entry {entry} does not verify")]
    Ed448Signature {
        entry: usize,
        #[source]
        source: ed448::Error,
    },
    #[error(transparent)]
    Tag(Error),
    #[error("{bytes} bytes are not a whole number of hybrid signatures of {signature_len} bytes")]
    SignaturesLength { bytes: usize, signature_len: usize },
}

impl HybridPubKey {
    /// Length of a key, in bytes: the SLH-DSA key's, then the Ed448 key's.
    pub const LEN: usize = SLH_DSA_KEY_LEN + Ed448PubKey::LEN;

    /// The tag of a key in its [`TaggedBase64`] form.
    pub const TAG: &'static str = ConsensusParameterSet::HYBRID_PUBLIC_KEY_TAG;

    pub fn new(slh_dsa: SlhDsaPubKey, ed448: Ed448PubKey) -> Self {
        Self { slh_dsa, ed448 }
    }

    pub fn slh_dsa(&self) -> SlhDsaPubKey {
        self.slh_dsa
    }

    pub fn ed448(&self) -> Ed448PubKey {
        self.ed448
    }

    /// Checks that both halves of `signature` sign [`LABEL`] and `message` under the matching
    /// halves of this key.
    ///
    /// A valid signature shows only that the holder of this key signed. The caller looks the key
    /// up in a stake table to learn whether that matters.
    ///
    /// The Ed448 half is checked first: it costs a fraction of the SLH-DSA check, so a signature
    /// of junk fails before the expensive one runs.
    pub fn verify(&self, message: &[u8], signature: &HybridSignature) -> Result<(), Error> {
        self.verify_halves(message, &signature.slh_dsa, &signature.ed448)
    }

    /// Checks two halves of a hybrid signature as [`HybridPubKey::verify`] checks a whole one, for
    /// a certificate, which holds the halves apart.
    pub(crate) fn verify_halves(
        &self,
        message: &[u8],
        slh_dsa: &SlhDsaSignature,
        ed448: &Ed448Signature,
    ) -> Result<(), Error> {
        let labelled = labelled(message);
        self.ed448.verify(&labelled, ed448)?;
        self.slh_dsa.verify(&labelled, slh_dsa)?;
        Ok(())
    }

    /// The key's bytes: the SLH-DSA key's, then the Ed448 key's.
    pub fn to_bytes(&self) -> [u8; HybridPubKey::LEN] {
        let mut bytes = [0; Self::LEN];
        let (slh_dsa, ed448) = bytes.split_at_mut(SLH_DSA_KEY_LEN);
        slh_dsa.copy_from_slice(self.slh_dsa.as_bytes());
        ed448.copy_from_slice(self.ed448.as_bytes());
        bytes
    }
}

impl HybridPrivKey {
    pub fn new(slh_dsa: SlhDsaPrivKey, ed448: Ed448PrivKey) -> Self {
        Self { slh_dsa, ed448 }
    }

    /// A new random key.
    #[cfg(feature = "openssl")]
    pub fn generate() -> Result<Self, Error> {
        Ok(Self::new(
            SlhDsaPrivKey::generate()?,
            Ed448PrivKey::generate()?,
        ))
    }

    /// Signs [`LABEL`] and `message` with both secrets.
    ///
    /// The SLH-DSA half takes milliseconds, so async callers run it on a blocking thread.
    pub fn sign(&self, message: &[u8]) -> Result<HybridSignature, Error> {
        let labelled = labelled(message);
        Ok(HybridSignature {
            slh_dsa: self.slh_dsa.sign(&labelled)?,
            ed448: self.ed448.sign(&labelled)?,
        })
    }

    pub fn public_key(&self) -> HybridPubKey {
        HybridPubKey::new(self.slh_dsa.public_key(), self.ed448.public_key())
    }

    pub fn slh_dsa(&self) -> &SlhDsaPrivKey {
        &self.slh_dsa
    }

    pub fn ed448(&self) -> &Ed448PrivKey {
        &self.ed448
    }
}

impl HybridSignature {
    /// Length of a signature, in bytes: the SLH-DSA signature's, then the Ed448 signature's.
    pub const LEN: usize = ConsensusParameterSet::SIGNATURE_LEN + Ed448Signature::LEN;

    /// The tag of a signature in its [`TaggedBase64`] form.
    pub const TAG: &'static str = ConsensusParameterSet::HYBRID_SIGNATURE_TAG;

    pub fn new(slh_dsa: SlhDsaSignature, ed448: Ed448Signature) -> Self {
        Self { slh_dsa, ed448 }
    }

    pub fn slh_dsa(&self) -> &SlhDsaSignature {
        &self.slh_dsa
    }

    pub fn ed448(&self) -> &Ed448Signature {
        &self.ed448
    }

    /// The signature's bytes: the SLH-DSA signature's, then the Ed448 signature's.
    pub fn to_bytes(&self) -> Vec<u8> {
        [self.slh_dsa.as_bytes(), self.ed448.as_bytes()].concat()
    }
}

impl HybridQc {
    /// The tag of a certificate's signatures in their [`TaggedBase64`] form.
    pub const TAG: &'static str = ConsensusParameterSet::HYBRID_CERTIFICATE_TAG;

    /// Builds a certificate from `signatures`, each under its signer's index in the stake table
    /// of `params`.
    ///
    /// As with [`SlhDsaQc::assemble`], the certificate lists them in index order, and the
    /// signatures themselves are not checked here.
    ///
    /// # Errors
    /// Fails if an index is outside the stake table, if there are no signatures, or if the
    /// signers hold less than the threshold.
    pub fn assemble(
        params: &HybridQcParams<'_>,
        signatures: &BTreeMap<usize, HybridSignature>,
    ) -> Result<Self, HybridQcError> {
        let entries = slh_dsa_entries(params.entries);
        let slh_dsa_signatures = signatures
            .iter()
            .map(|(&index, signature)| (index, signature.slh_dsa.clone()))
            .collect();
        let slh_dsa = SlhDsaQc::assemble(&params.slh_dsa(&entries), &slh_dsa_signatures)?;
        let ed448 = signatures
            .values()
            .map(|signature| signature.ed448.clone())
            .collect();
        Ok(Self::from_halves(slh_dsa, ed448))
    }

    /// Checks that there are signers, that they hold the threshold stake, and that both halves of
    /// each signer's signature sign [`LABEL`] and `message`.
    ///
    /// Returns the stake of the signers.
    pub fn check(
        &self,
        params: &HybridQcParams<'_>,
        message: &[u8],
    ) -> Result<U256, HybridQcError> {
        let labelled = labelled(message);
        let entries = slh_dsa_entries(params.entries);
        // The SLH-DSA check runs first because it also matches the signer bits to the stake table
        // and checks the stake. After it, each set bit names an entry. It stops at the first bad
        // signature, so a certificate of junk costs one SLH-DSA check, not one per signer.
        let stake = self.slh_dsa.check(&params.slh_dsa(&entries), &labelled)?;
        for (entry, _, signature) in self.signer_signatures() {
            params.entries[entry]
                .stake_key
                .ed448
                .verify(&labelled, signature)
                .map_err(|source| HybridQcError::Ed448Signature { entry, source })?;
        }
        Ok(stake)
    }

    /// Which stake table entries signed, one bit per entry.
    pub fn signers(&self) -> &BitSlice {
        self.slh_dsa.signers()
    }

    /// The SLH-DSA halves, as an SLH-DSA certificate of the same signers.
    pub fn slh_dsa(&self) -> &SlhDsaQc {
        &self.slh_dsa
    }

    /// The Ed448 halves, in the order of the set signer bits.
    pub fn ed448_signatures(&self) -> &[Ed448Signature] {
        &self.ed448
    }

    /// SHA-256 of the SLH-DSA halves' digest, then the Ed448 halves joined end to end.
    pub(crate) fn signatures_digest(&self) -> &[u8; 32] {
        &self.signatures_digest
    }

    /// Each signer's stake table index and the two halves of its signature, in the order of the
    /// set signer bits.
    pub(crate) fn signer_signatures(
        &self,
    ) -> impl Iterator<Item = (usize, &SlhDsaSignature, &Ed448Signature)> + '_ {
        self.signers()
            .iter_ones()
            .zip(self.slh_dsa.signatures())
            .zip(&self.ed448)
            .map(|((entry, slh_dsa), ed448)| (entry, slh_dsa, ed448))
    }

    /// The bytes a certificate commitment covers: the signer bits and a SHA-256 digest of both
    /// halves' signatures.
    ///
    /// They reach every leaf commitment, so they are a consensus rule. The layout is the SLH-DSA
    /// certificate's up to the last label, which differs so that the two never give the same
    /// bytes.
    pub fn commitment_bytes(&self) -> Vec<u8> {
        let signers = bincode_opts()
            .serialize(self.signers())
            .expect("signer bits serialize into a vector");
        [
            b"Yes".as_slice(),
            b"bitvec proof",
            &signers,
            b"slh-dsa ed448 signatures digest",
            &self.signatures_digest,
        ]
        .concat()
    }

    /// The hybrid signatures joined end to end, as the certificate's tagged value holds them.
    pub(crate) fn joined_signatures(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.ed448.len() * HybridSignature::LEN);
        for (_, slh_dsa, ed448) in self.signer_signatures() {
            bytes.extend_from_slice(slh_dsa.as_bytes());
            bytes.extend_from_slice(ed448.as_bytes());
        }
        bytes
    }

    /// The certificate of `signers` whose hybrid signatures `bytes` holds, joined end to end.
    pub(crate) fn from_joined_signatures(
        signers: BitVec,
        bytes: &[u8],
    ) -> Result<Self, HybridQcError> {
        // A chunk fails to parse only if it is short, and only the last one of a value whose
        // length is not a multiple of a signature's is short.
        let signatures = bytes
            .chunks(HybridSignature::LEN)
            .map(HybridSignature::try_from)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| HybridQcError::SignaturesLength {
                bytes: bytes.len(),
                signature_len: HybridSignature::LEN,
            })?;
        Self::new(signers, signatures)
    }

    /// The certificate of `signers` and their `signatures`, in the order of the set bits: the
    /// only way to build one from parts, so every certificate has one signature for each signer.
    pub(crate) fn new(
        signers: BitVec,
        signatures: Vec<HybridSignature>,
    ) -> Result<Self, HybridQcError> {
        let (slh_dsa, ed448): (Vec<_>, Vec<_>) = signatures
            .into_iter()
            .map(|signature| (signature.slh_dsa, signature.ed448))
            .unzip();
        // The SLH-DSA certificate checks that there is one signature for each signer.
        let slh_dsa = SlhDsaQc::new(signers, slh_dsa)?;
        Ok(Self::from_halves(slh_dsa, ed448))
    }

    /// The certificate of an SLH-DSA certificate and one Ed448 signature for each of its
    /// signatures.
    fn from_halves(slh_dsa: SlhDsaQc, ed448: Vec<Ed448Signature>) -> Self {
        debug_assert_eq!(slh_dsa.signatures().len(), ed448.len());
        let mut digest = Sha256::new();
        digest.update(slh_dsa.signatures_digest());
        for signature in &ed448 {
            digest.update(signature.as_bytes());
        }
        Self {
            slh_dsa,
            ed448,
            signatures_digest: digest.finalize().into(),
        }
    }
}

impl HybridQcParams<'_> {
    /// The parameters of the SLH-DSA certificate of the same stake table, whose keys are
    /// `entries`.
    fn slh_dsa<'b>(
        &self,
        entries: &'b [StakeTableEntry<SlhDsaPubKey>],
    ) -> CertificateParams<'b, ConsensusParameterSet> {
        CertificateParams {
            entries,
            threshold: self.threshold,
        }
    }
}

impl ToFieldsLightClientCompat for HybridPubKey {
    /// As many as a BLS or an SLH-DSA key gives, so a stake table entry keeps its shape.
    const SIZE: usize = 3;

    /// A digest of the parameter set's name and both keys, and two zeros.
    ///
    /// Its label is not the SLH-DSA key's, so a hybrid key and its SLH-DSA half give different
    /// fields. The digest is cut to 31 bytes, which fit the field without reduction.
    fn to_fields(&self) -> Vec<CircuitField> {
        let digest = Sha256::new()
            .chain_update(b"SLH-DSA and Ed448 light client key")
            .chain_update(ConsensusParameterSet::NAME.to_bytes())
            .chain_update(self.slh_dsa.as_bytes())
            .chain_update(self.ed448.as_bytes())
            .finalize();
        vec![
            CircuitField::from_le_bytes_mod_order(&digest[..31]),
            CircuitField::zero(),
            CircuitField::zero(),
        ]
    }
}

impl From<TagMismatch> for Error {
    fn from(TagMismatch { expected, actual }: TagMismatch) -> Self {
        Self::Tag { expected, actual }
    }
}

impl TryFrom<&[u8]> for HybridPubKey {
    type Error = Error;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        if bytes.len() != Self::LEN {
            return Err(Error::PublicKeyLength {
                expected: Self::LEN,
                actual: bytes.len(),
            });
        }
        let (slh_dsa, ed448) = bytes.split_at(SLH_DSA_KEY_LEN);
        Ok(Self::new(slh_dsa.try_into()?, ed448.try_into()?))
    }
}

impl TryFrom<&[u8]> for HybridSignature {
    type Error = Error;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        if bytes.len() != Self::LEN {
            return Err(Error::SignatureLength {
                expected: Self::LEN,
                actual: bytes.len(),
            });
        }
        let (slh_dsa, ed448) = bytes.split_at(ConsensusParameterSet::SIGNATURE_LEN);
        Ok(Self::new(slh_dsa.try_into()?, ed448.try_into()?))
    }
}

crate::tagged_bytes::tagged_base64!(HybridPubKey, Error, to_bytes);
crate::tagged_bytes::tagged_base64!(HybridSignature, Error, to_bytes);

impl From<&HybridQc> for (TaggedBase64, BitVec) {
    fn from(certificate: &HybridQc) -> Self {
        (
            tagged(HybridQc::TAG, &certificate.joined_signatures()),
            certificate.signers().to_bitvec(),
        )
    }
}

impl TryFrom<(TaggedBase64, BitVec)> for HybridQc {
    type Error = HybridQcError;

    fn try_from((signatures, signers): (TaggedBase64, BitVec)) -> Result<Self, Self::Error> {
        let bytes = untagged(Self::TAG, &signatures)
            .map_err(|mismatch| HybridQcError::Tag(mismatch.into()))?;
        Self::from_joined_signatures(signers, bytes)
    }
}

impl Serialize for HybridQc {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        <(TaggedBase64, BitVec)>::from(self).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for HybridQc {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let pair = <(TaggedBase64, BitVec)>::deserialize(deserializer)?;
        Self::try_from(pair).map_err(D::Error::custom)
    }
}

impl Display for HybridPubKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", TaggedBase64::from(self))
    }
}

impl Debug for HybridPubKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

impl Debug for HybridPrivKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HybridPrivKey")
            .field("public", &self.public_key())
            .finish_non_exhaustive()
    }
}

/// Length of an SLH-DSA key of the consensus parameter set, in bytes.
const SLH_DSA_KEY_LEN: usize = <ConsensusParameterSet as ParameterSet>::PUBLIC_KEY_LEN;

/// [`LABEL`] and `message`, as each half of a hybrid signature signs them.
fn labelled(message: &[u8]) -> Vec<u8> {
    [LABEL, message].concat()
}

/// The SLH-DSA halves of a stake table's keys, for the SLH-DSA certificate of the same signers.
fn slh_dsa_entries(
    entries: &[StakeTableEntry<HybridPubKey>],
) -> Vec<StakeTableEntry<SlhDsaPubKey>> {
    entries
        .iter()
        .map(|entry| StakeTableEntry {
            stake_key: entry.stake_key.slh_dsa,
            stake_amount: entry.stake_amount,
        })
        .collect()
}
