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
    slh_dsa::{SlhDsaPrivKey, SlhDsaQc, SlhDsaSignature},
    traits::signature_key::PrivateSignatureKey,
    utils::bincode_opts,
};

/// A signature by one consensus key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ConsensusSignature {
    Bls(BLSSignature),
    SlhDsa(SlhDsaSignature),
}

/// A certificate: the signatures of a quorum over one message, with one bit per stake table
/// entry.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ConsensusQc {
    /// A BLS aggregate and its signer bits.
    Bls(BLSSignature, BitVec),
    /// The SLH-DSA signatures and their signer bits.
    SlhDsa(SlhDsaQc),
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
            Self::SlhDsa(certificate) => certificate.signers(),
        }
    }

    /// The bytes a certificate commitment covers.
    ///
    /// They reach every leaf commitment, so for BLS they must stay the bytes of the bare pair.
    pub fn commitment_bytes(&self) -> Vec<u8> {
        match self {
            Self::Bls(signature, signers) => bls_commitment_bytes(signature, signers),
            Self::SlhDsa(certificate) => certificate.commitment_bytes(),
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

pub(crate) fn malformed(tag: String, error: impl Display) -> ConsensusDecodeError {
    ConsensusDecodeError::Malformed {
        tag,
        reason: error.to_string(),
    }
}
