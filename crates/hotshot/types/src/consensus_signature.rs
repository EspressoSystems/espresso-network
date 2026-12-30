//! The signature, certificate and private key types of consensus.
//!
//! Each holds a BLS value or an SLH-DSA value. A BLS value encodes to exactly the bytes the bare
//! BLS type encodes to, in bincode and in JSON, so binaries with and without these types read
//! each other's BLS messages. An SLH-DSA value encodes under its own tags, which an older binary
//! rejects.

use std::fmt::Display;

use bincode::Options;
use bitvec::{slice::BitSlice, vec::BitVec};
use jf_signature::constants::tag::BLS_SIGNING_KEY;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use tagged_base64::{Tagged, TaggedBase64, Tb64Error};

use crate::{
    signature_key::{BLSPrivKey, BLSSignature},
    slh_dsa::{
        CertificateError, ConsensusParameterSet, ParameterSet, SignaturesDigest, SlhDsaPrivKey,
        SlhDsaQc, SlhDsaQcDigest, SlhDsaSignature, StrippedSignatures,
    },
    traits::signature_key::{PrivateSignatureKey, SchemeId},
    utils::bincode_opts,
};

/// A signature by one consensus key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ConsensusSignature {
    Bls(BLSSignature),
    SlhDsa(SlhDsaSignature),
    /// A BLS and an SLH-DSA signature over the same data, as a vote for an upgrade to the signing
    /// version carries them.
    Dual(BLSSignature, SlhDsaSignature),
    /// No signature. A request named by an SLH-DSA key, and a record stored in an SLH-DSA epoch,
    /// carry it instead of a signature; no key validates it.
    Placeholder,
}

/// The tag of [`ConsensusSignature::Placeholder`], whose value is empty.
pub const PLACEHOLDER_SIGNATURE_TAG: &str = "PLACEHOLDER_SIG";

/// A certificate: the signatures of a quorum over one message, with one bit per stake table
/// entry.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ConsensusQc {
    /// A BLS aggregate and its signer bits.
    Bls(BLSSignature, BitVec),
    /// The SLH-DSA signatures and their signer bits.
    SlhDsa(SlhDsaQc),
    /// The BLS aggregate of a BLS stake table's signers, and one SLH-DSA signature for each of
    /// them, under the one bit vector the SLH-DSA certificate holds.
    Dual(BLSSignature, SlhDsaQc),
    /// The digest form of [`Self::SlhDsa`]: the signer bits and a digest of the signatures, which
    /// are gone. It has the commitment of the certificate it stands in for, and passes no
    /// signature check.
    SlhDsaDigest(SlhDsaQcDigest),
}

/// A node's consensus secrets: a BLS secret, always, and an SLH-DSA secret once the node has
/// one.
///
/// It encodes as its BLS secret alone, in the bytes and under the tag of a bare BLS secret, so
/// key files and key strings keep their form. The SLH-DSA secret is loaded on its own.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ConsensusPrivKey {
    bls: BLSPrivKey,
    slh_dsa: Option<SlhDsaPrivKey>,
}

/// Why a tagged value is not a consensus signature or certificate.
#[derive(Debug, thiserror::Error)]
pub enum ConsensusDecodeError {
    #[error("unknown tag {0}")]
    UnknownTag(String),
    #[error("malformed {tag} value: {reason}")]
    Malformed { tag: String, reason: String },
    #[error("not a tagged value: {0}")]
    NotTagged(#[from] Tb64Error),
}

impl ConsensusQc {
    /// Which stake table entries signed, one bit per entry.
    pub fn signer_bits(&self) -> &BitSlice {
        match self {
            Self::Bls(_, signers) => signers,
            Self::SlhDsa(certificate) | Self::Dual(_, certificate) => certificate.signers(),
            Self::SlhDsaDigest(digest) => digest.signers(),
        }
    }

    /// The scheme of the stake table whose members signed.
    pub fn scheme(&self) -> SchemeId {
        match self {
            // A dual certificate is of a BLS stake table's signers.
            Self::Bls(..) | Self::Dual(..) => SchemeId::Bls,
            Self::SlhDsa(_) | Self::SlhDsaDigest(_) => SchemeId::SlhDsa,
        }
    }

    /// Whether this is [`Self::SlhDsaDigest`], which holds no signatures.
    pub fn is_digest_form(&self) -> bool {
        matches!(self, Self::SlhDsaDigest(_))
    }

    /// Turns an SLH-DSA certificate into its digest form, and returns the signatures it had. Any
    /// other certificate stays as it is.
    pub fn strip_signatures(&mut self) -> Option<(SignaturesDigest, Vec<u8>)> {
        let Self::SlhDsa(certificate) = self else {
            return None;
        };
        let digest = certificate.digest().clone();
        let signatures = certificate.joined_signatures();
        let removed = (digest.signatures_digest(), signatures);
        *self = Self::SlhDsaDigest(digest);
        Some(removed)
    }

    /// Turns the digest form back into the certificate, if `signatures` has its signatures.
    ///
    /// # Errors
    /// If the signatures under its digest are not the ones the certificate had.
    pub fn restore_signatures(
        &mut self,
        signatures: &StrippedSignatures,
    ) -> Result<(), CertificateError> {
        if let Self::SlhDsaDigest(digest) = self
            && let Some(signatures) = signatures.get(&digest.signatures_digest())
        {
            *self = Self::SlhDsa(digest.restore(signatures)?);
        }
        Ok(())
    }

    /// The bytes a certificate commitment covers.
    ///
    /// They reach every leaf commitment, so for BLS they must stay the bytes of the bare pair.
    pub fn commitment_bytes(&self) -> Vec<u8> {
        match self {
            Self::Bls(signature, signers) => bls_commitment_bytes(signature, signers),
            Self::SlhDsa(certificate) => certificate.commitment_bytes(),
            Self::SlhDsaDigest(digest) => digest.commitment_bytes(),
            Self::Dual(aggregate, certificate) => [
                bls_commitment_bytes(aggregate, certificate.signers()).as_slice(),
                b"slh-dsa signatures digest",
                certificate.signatures_digest(),
            ]
            .concat(),
        }
    }

    /// The certificate a pair of a tagged value and signer bits holds, chosen by the tag.
    fn from_pair((tagged, signers): (TaggedBase64, BitVec)) -> Result<Self, ConsensusDecodeError> {
        let tag = tagged.tag();
        if tag == BLSSignature::tag() {
            let signature = BLSSignature::try_from(&tagged).map_err(|err| malformed(tag, err))?;
            Ok(Self::Bls(signature, signers))
        } else if tag == SlhDsaQc::TAG {
            SlhDsaQc::try_from((tagged, signers))
                .map(Self::SlhDsa)
                .map_err(|err| malformed(tag, err))
        } else if tag == SlhDsaQcDigest::TAG {
            SlhDsaQcDigest::try_from((tagged, signers))
                .map(Self::SlhDsaDigest)
                .map_err(|err| malformed(tag, err))
        } else if tag == ConsensusParameterSet::DUAL_CERTIFICATE_TAG {
            dual_certificate(tagged.as_ref(), signers).map_err(|err| malformed(tag, err))
        } else {
            Err(ConsensusDecodeError::UnknownTag(tag))
        }
    }
}

impl ConsensusPrivKey {
    pub fn new(bls: BLSPrivKey, slh_dsa: Option<SlhDsaPrivKey>) -> Self {
        Self { bls, slh_dsa }
    }

    pub fn bls(&self) -> &BLSPrivKey {
        &self.bls
    }

    pub fn slh_dsa(&self) -> Option<&SlhDsaPrivKey> {
        self.slh_dsa.as_ref()
    }
}

impl PrivateSignatureKey for ConsensusPrivKey {
    fn to_bytes(&self) -> Vec<u8> {
        PrivateSignatureKey::to_bytes(&self.bls)
    }

    fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        <BLSPrivKey as PrivateSignatureKey>::from_bytes(bytes).map(Self::from)
    }

    fn to_tagged_base64(&self) -> Result<TaggedBase64, Tb64Error> {
        PrivateSignatureKey::to_tagged_base64(&self.bls)
    }
}

impl TryFrom<&TaggedBase64> for ConsensusPrivKey {
    type Error = ConsensusDecodeError;

    fn try_from(tagged: &TaggedBase64) -> Result<Self, Self::Error> {
        let tag = tagged.tag();
        if tag == BLS_SIGNING_KEY {
            BLSPrivKey::try_from(tagged)
                .map(Self::from)
                .map_err(|err| malformed(tag, err))
        } else {
            Err(ConsensusDecodeError::UnknownTag(tag))
        }
    }
}

impl From<BLSPrivKey> for ConsensusPrivKey {
    fn from(bls: BLSPrivKey) -> Self {
        Self::new(bls, None)
    }
}

impl From<BLSSignature> for ConsensusSignature {
    fn from(signature: BLSSignature) -> Self {
        Self::Bls(signature)
    }
}

impl From<(BLSSignature, BitVec)> for ConsensusQc {
    fn from((signature, signers): (BLSSignature, BitVec)) -> Self {
        Self::Bls(signature, signers)
    }
}

impl From<&ConsensusSignature> for TaggedBase64 {
    fn from(signature: &ConsensusSignature) -> Self {
        match signature {
            ConsensusSignature::Bls(signature) => signature.into(),
            ConsensusSignature::SlhDsa(signature) => signature.into(),
            ConsensusSignature::Dual(bls, slh_dsa) => tagged(
                ConsensusParameterSet::DUAL_SIGNATURE_TAG,
                &[bls_bytes(bls).as_slice(), slh_dsa.as_bytes()].concat(),
            ),
            ConsensusSignature::Placeholder => tagged(PLACEHOLDER_SIGNATURE_TAG, &[]),
        }
    }
}

impl From<ConsensusSignature> for TaggedBase64 {
    fn from(signature: ConsensusSignature) -> Self {
        (&signature).into()
    }
}

impl TryFrom<&TaggedBase64> for ConsensusSignature {
    type Error = ConsensusDecodeError;

    fn try_from(tagged: &TaggedBase64) -> Result<Self, Self::Error> {
        let tag = tagged.tag();
        if tag == BLSSignature::tag() {
            BLSSignature::try_from(tagged)
                .map(Self::Bls)
                .map_err(|err| malformed(tag, err))
        } else if tag == SlhDsaSignature::TAG {
            SlhDsaSignature::try_from(tagged)
                .map(Self::SlhDsa)
                .map_err(|err| malformed(tag, err))
        } else if tag == ConsensusParameterSet::DUAL_SIGNATURE_TAG {
            dual_signature(tagged.as_ref()).map_err(|err| malformed(tag, err))
        } else if tag == PLACEHOLDER_SIGNATURE_TAG {
            placeholder(tagged.as_ref()).map_err(|err| malformed(tag, err))
        } else {
            Err(ConsensusDecodeError::UnknownTag(tag))
        }
    }
}

/// A BLS signature serializes as its [`TaggedBase64`], so serializing both forms that way keeps
/// the bytes of a BLS signature.
impl Serialize for ConsensusSignature {
    fn serialize<Ser: Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        TaggedBase64::from(self).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ConsensusSignature {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let tagged = TaggedBase64::deserialize(deserializer)?;
        Self::try_from(&tagged).map_err(D::Error::custom)
    }
}

/// A BLS certificate serializes as the pair of its signature's [`TaggedBase64`] and its signer
/// bits, and an SLH-DSA certificate as a pair of the same shape.
impl Serialize for ConsensusQc {
    fn serialize<Ser: Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        match self {
            Self::Bls(signature, signers) => {
                (TaggedBase64::from(signature), signers).serialize(serializer)
            },
            Self::SlhDsa(certificate) => {
                <(TaggedBase64, BitVec)>::from(certificate).serialize(serializer)
            },
            Self::SlhDsaDigest(digest) => {
                <(TaggedBase64, BitVec)>::from(digest).serialize(serializer)
            },
            Self::Dual(aggregate, certificate) => {
                let value = [bls_bytes(aggregate), certificate.joined_signatures()].concat();
                (
                    tagged(ConsensusParameterSet::DUAL_CERTIFICATE_TAG, &value),
                    certificate.signers(),
                )
                    .serialize(serializer)
            },
        }
    }
}

impl<'de> Deserialize<'de> for ConsensusQc {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let pair = <(TaggedBase64, BitVec)>::deserialize(deserializer)?;
        Self::from_pair(pair).map_err(D::Error::custom)
    }
}

/// The bytes a commitment of a BLS certificate covers: labels, the signer bits and the aggregate,
/// as consensus has always hashed them.
fn bls_commitment_bytes(signature: &BLSSignature, signers: &BitSlice) -> Vec<u8> {
    let mut bytes = vec![];
    bytes.extend("Yes".as_bytes());

    let signers_bytes = bincode_opts()
        .serialize(signers)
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

/// The dual signature a tagged value holds: the BLS signature's bytes, then the SLH-DSA
/// signature's, whose length is fixed.
fn dual_signature(value: &[u8]) -> Result<ConsensusSignature, String> {
    let bls_len = value
        .len()
        .checked_sub(ConsensusParameterSet::SIGNATURE_LEN)
        .ok_or("shorter than an SLH-DSA signature")?;
    let (bls, slh_dsa) = value.split_at(bls_len);
    let slh_dsa = SlhDsaSignature::try_from(slh_dsa).map_err(|err| err.to_string())?;
    Ok(ConsensusSignature::Dual(bls_signature(bls)?, slh_dsa))
}

/// The dual certificate of `signers` a tagged value holds: the BLS aggregate's bytes, then one
/// SLH-DSA signature for each signer.
fn dual_certificate(value: &[u8], signers: BitVec) -> Result<ConsensusQc, String> {
    let slh_dsa_len = signers
        .count_ones()
        .checked_mul(ConsensusParameterSet::SIGNATURE_LEN)
        .ok_or("too many signers")?;
    let bls_len = value
        .len()
        .checked_sub(slh_dsa_len)
        .ok_or("shorter than the signers' SLH-DSA signatures")?;
    let (aggregate, signatures) = value.split_at(bls_len);
    let certificate =
        SlhDsaQc::from_joined_signatures(signers, signatures).map_err(|err| err.to_string())?;
    Ok(ConsensusQc::Dual(bls_signature(aggregate)?, certificate))
}

/// The bytes a BLS signature's [`TaggedBase64`] holds.
fn bls_bytes(signature: &BLSSignature) -> Vec<u8> {
    TaggedBase64::from(signature).as_ref().to_vec()
}

/// The BLS signature whose [`TaggedBase64`] holds exactly `bytes`.
///
/// A BLS signature decodes from the front of its bytes and ignores the rest, so the bytes are
/// compared with the signature's own: else a dual value could carry bytes between its halves, or
/// one SLH-DSA signature more than it has signers.
fn bls_signature(bytes: &[u8]) -> Result<BLSSignature, String> {
    let signature = BLSSignature::try_from(&tagged(&BLSSignature::tag(), bytes))
        .map_err(|err| err.to_string())?;
    if bls_bytes(&signature) != bytes {
        return Err("not exactly the bytes of a BLS signature".to_string());
    }
    Ok(signature)
}

/// The placeholder holds no bytes.
fn placeholder(bytes: &[u8]) -> Result<ConsensusSignature, String> {
    if bytes.is_empty() {
        Ok(ConsensusSignature::Placeholder)
    } else {
        Err(format!(
            "the placeholder holds no bytes, not {}",
            bytes.len()
        ))
    }
}

fn tagged(tag: &str, bytes: &[u8]) -> TaggedBase64 {
    TaggedBase64::new(tag, bytes).expect("the tags of this module are valid base64 tags")
}

pub(crate) fn malformed(tag: String, error: impl Display) -> ConsensusDecodeError {
    ConsensusDecodeError::Malformed {
        tag,
        reason: error.to_string(),
    }
}
