//! The signature, certificate and private key types of consensus.
//!
//! Each holds BLS or a second scheme: SLH-DSA in production, a mock in tests. A BLS value
//! encodes to exactly the bytes the bare BLS type encodes to, in bincode and in JSON, so binaries
//! with and without these types read each other's BLS messages. The second scheme encodes under
//! its own tags, which an older binary rejects.

use std::{
    fmt::{self, Debug, Display},
    hash::{Hash, Hasher},
};

use bitvec::{slice::BitSlice, vec::BitVec};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use tagged_base64::{Tagged, TaggedBase64};

use crate::{
    signature_key::{BLSPrivKey, BLSPubKey, BLSSignature},
    slh_dsa::{Certificate, ConsensusParameterSet, ParameterSet, Signature, SlhDsa},
    traits::{scheme::Scheme, signature_key::SignatureKey},
};

/// The second scheme consensus signs with in production.
pub type SlhDsaScheme = SlhDsa<ConsensusParameterSet>;

/// A [`Scheme`] that consensus can switch to from BLS.
///
/// Its signatures and aggregates carry their own [`TaggedBase64`] tags, so the consensus types
/// tell them apart from BLS values by the tag.
pub trait TaggedScheme: Scheme {
    /// The tag of a signature.
    const SIGNATURE_TAG: &'static str;

    /// The tag of an aggregate.
    const AGGREGATE_TAG: &'static str;

    /// The signature under the scheme's own tag.
    fn signature_to_tagged(signature: &Self::Signature) -> TaggedBase64;

    /// The signature `tagged` holds.
    ///
    /// # Errors
    /// Fails on another tag, or on bytes that are not a signature.
    fn signature_from_tagged(tagged: &TaggedBase64) -> Result<Self::Signature, Self::Error>;

    /// The aggregate as the pair a BLS certificate serializes as: a tagged value and the signer
    /// bits.
    fn aggregate_to_pair(aggregate: &Self::Aggregate) -> (TaggedBase64, BitVec);

    /// The aggregate `pair` holds.
    ///
    /// # Errors
    /// Fails on another tag, or when the pair is not a valid aggregate.
    fn aggregate_from_pair(
        pair: (TaggedBase64, BitVec),
    ) -> Result<Self::Aggregate, Self::AggregateError>;
}

/// A signature by one consensus key.
pub enum ConsensusSignature<S: TaggedScheme = SlhDsaScheme> {
    Bls(BLSSignature),
    SlhDsa(S::Signature),
}

/// A certificate: the signatures of a quorum over one message, with one bit per stake table
/// entry.
pub enum ConsensusQc<S: TaggedScheme = SlhDsaScheme> {
    /// A BLS aggregate and its signer bits.
    Bls(BLSSignature, BitVec),
    SlhDsa(S::Aggregate),
}

/// A node's consensus secrets: a BLS secret, always, and a secret of the second scheme once the
/// node has one.
pub struct ConsensusPrivKey<S: TaggedScheme = SlhDsaScheme> {
    bls: BLSPrivKey,
    slh_dsa: Option<S::SecretKey>,
}

/// Why a tagged value is not a consensus signature or certificate.
#[derive(Debug, thiserror::Error)]
pub enum ConsensusDecodeError {
    #[error("unknown tag {0}")]
    UnknownTag(String),
    #[error("malformed {tag} value: {reason}")]
    Malformed { tag: String, reason: String },
}

impl<S: TaggedScheme> ConsensusQc<S> {
    /// Which stake table entries signed, one bit per entry.
    pub fn signer_bits(&self) -> &BitSlice {
        match self {
            Self::Bls(_, signers) => signers,
            Self::SlhDsa(aggregate) => S::signer_bits(aggregate),
        }
    }

    /// The bytes a certificate commitment covers.
    ///
    /// For BLS they are the bytes `BLSPubKey`'s `commitment_bytes` covers for the bare pair.
    pub fn commitment_bytes(&self) -> Vec<u8> {
        match self {
            Self::Bls(signature, signers) => {
                <BLSPubKey as SignatureKey>::commitment_bytes(&(signature.clone(), signers.clone()))
            },
            Self::SlhDsa(aggregate) => S::commitment_bytes(aggregate),
        }
    }

    /// The certificate a pair of a tagged value and signer bits holds, chosen by the tag.
    fn from_pair((tagged, signers): (TaggedBase64, BitVec)) -> Result<Self, ConsensusDecodeError> {
        let tag = tagged.tag();
        if tag == BLSSignature::tag() {
            let signature = BLSSignature::try_from(&tagged).map_err(|err| malformed(tag, err))?;
            Ok(Self::Bls(signature, signers))
        } else if tag == S::AGGREGATE_TAG {
            S::aggregate_from_pair((tagged, signers))
                .map(Self::SlhDsa)
                .map_err(|err| malformed(tag, err))
        } else {
            Err(ConsensusDecodeError::UnknownTag(tag))
        }
    }
}

impl<S: TaggedScheme> ConsensusPrivKey<S> {
    pub fn new(bls: BLSPrivKey, slh_dsa: Option<S::SecretKey>) -> Self {
        Self { bls, slh_dsa }
    }

    pub fn bls(&self) -> &BLSPrivKey {
        &self.bls
    }

    pub fn slh_dsa(&self) -> Option<&S::SecretKey> {
        self.slh_dsa.as_ref()
    }
}

impl<S: TaggedScheme> From<BLSPrivKey> for ConsensusPrivKey<S> {
    fn from(bls: BLSPrivKey) -> Self {
        Self::new(bls, None)
    }
}

impl<S: TaggedScheme> From<BLSSignature> for ConsensusSignature<S> {
    fn from(signature: BLSSignature) -> Self {
        Self::Bls(signature)
    }
}

impl<S: TaggedScheme> From<(BLSSignature, BitVec)> for ConsensusQc<S> {
    fn from((signature, signers): (BLSSignature, BitVec)) -> Self {
        Self::Bls(signature, signers)
    }
}

impl<S: TaggedScheme> From<&ConsensusSignature<S>> for TaggedBase64 {
    fn from(signature: &ConsensusSignature<S>) -> Self {
        match signature {
            ConsensusSignature::Bls(signature) => signature.into(),
            ConsensusSignature::SlhDsa(signature) => S::signature_to_tagged(signature),
        }
    }
}

impl<S: TaggedScheme> From<ConsensusSignature<S>> for TaggedBase64 {
    fn from(signature: ConsensusSignature<S>) -> Self {
        (&signature).into()
    }
}

impl<S: TaggedScheme> TryFrom<&TaggedBase64> for ConsensusSignature<S> {
    type Error = ConsensusDecodeError;

    fn try_from(tagged: &TaggedBase64) -> Result<Self, Self::Error> {
        let tag = tagged.tag();
        if tag == BLSSignature::tag() {
            BLSSignature::try_from(tagged)
                .map(Self::Bls)
                .map_err(|err| malformed(tag, err))
        } else if tag == S::SIGNATURE_TAG {
            S::signature_from_tagged(tagged)
                .map(Self::SlhDsa)
                .map_err(|err| malformed(tag, err))
        } else {
            Err(ConsensusDecodeError::UnknownTag(tag))
        }
    }
}

/// A BLS signature serializes as its [`TaggedBase64`], so serializing both forms that way keeps
/// the bytes of a BLS signature.
impl<S: TaggedScheme> Serialize for ConsensusSignature<S> {
    fn serialize<Ser: Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        TaggedBase64::from(self).serialize(serializer)
    }
}

impl<'de, S: TaggedScheme> Deserialize<'de> for ConsensusSignature<S> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let tagged = TaggedBase64::deserialize(deserializer)?;
        Self::try_from(&tagged).map_err(D::Error::custom)
    }
}

/// A BLS certificate serializes as the pair of its signature's [`TaggedBase64`] and its signer
/// bits, and the second scheme's aggregate as a pair of the same shape.
impl<S: TaggedScheme> Serialize for ConsensusQc<S> {
    fn serialize<Ser: Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        match self {
            Self::Bls(signature, signers) => {
                (TaggedBase64::from(signature), signers).serialize(serializer)
            },
            Self::SlhDsa(aggregate) => S::aggregate_to_pair(aggregate).serialize(serializer),
        }
    }
}

impl<'de, S: TaggedScheme> Deserialize<'de> for ConsensusQc<S> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let pair = <(TaggedBase64, BitVec)>::deserialize(deserializer)?;
        Self::from_pair(pair).map_err(D::Error::custom)
    }
}

impl<P: ParameterSet> TaggedScheme for SlhDsa<P> {
    const AGGREGATE_TAG: &'static str = Certificate::<P>::TAG;
    const SIGNATURE_TAG: &'static str = Signature::<P>::TAG;

    fn signature_to_tagged(signature: &Self::Signature) -> TaggedBase64 {
        signature.into()
    }

    fn signature_from_tagged(tagged: &TaggedBase64) -> Result<Self::Signature, Self::Error> {
        Signature::try_from(tagged)
    }

    fn aggregate_to_pair(aggregate: &Self::Aggregate) -> (TaggedBase64, BitVec) {
        aggregate.into()
    }

    fn aggregate_from_pair(
        pair: (TaggedBase64, BitVec),
    ) -> Result<Self::Aggregate, Self::AggregateError> {
        Certificate::try_from(pair)
    }
}

impl<S: TaggedScheme> Clone for ConsensusSignature<S> {
    fn clone(&self) -> Self {
        match self {
            Self::Bls(signature) => Self::Bls(signature.clone()),
            Self::SlhDsa(signature) => Self::SlhDsa(signature.clone()),
        }
    }
}

impl<S: TaggedScheme> Debug for ConsensusSignature<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bls(signature) => f.debug_tuple("Bls").field(signature).finish(),
            Self::SlhDsa(signature) => f.debug_tuple("SlhDsa").field(signature).finish(),
        }
    }
}

impl<S: TaggedScheme> PartialEq for ConsensusSignature<S> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Bls(a), Self::Bls(b)) => a == b,
            (Self::SlhDsa(a), Self::SlhDsa(b)) => a == b,
            _ => false,
        }
    }
}

impl<S: TaggedScheme> Eq for ConsensusSignature<S> {}

impl<S: TaggedScheme> Hash for ConsensusSignature<S> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Self::Bls(signature) => (0u8, signature).hash(state),
            Self::SlhDsa(signature) => (1u8, signature).hash(state),
        }
    }
}

impl<S: TaggedScheme> Clone for ConsensusQc<S> {
    fn clone(&self) -> Self {
        match self {
            Self::Bls(signature, signers) => Self::Bls(signature.clone(), signers.clone()),
            Self::SlhDsa(aggregate) => Self::SlhDsa(aggregate.clone()),
        }
    }
}

impl<S: TaggedScheme> Debug for ConsensusQc<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bls(signature, signers) => f
                .debug_tuple("Bls")
                .field(signature)
                .field(signers)
                .finish(),
            Self::SlhDsa(aggregate) => f.debug_tuple("SlhDsa").field(aggregate).finish(),
        }
    }
}

impl<S: TaggedScheme> PartialEq for ConsensusQc<S> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Bls(a, a_signers), Self::Bls(b, b_signers)) => a == b && a_signers == b_signers,
            (Self::SlhDsa(a), Self::SlhDsa(b)) => a == b,
            _ => false,
        }
    }
}

impl<S: TaggedScheme> Eq for ConsensusQc<S> {}

impl<S: TaggedScheme> Hash for ConsensusQc<S> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Self::Bls(signature, signers) => (0u8, signature, signers).hash(state),
            Self::SlhDsa(aggregate) => (1u8, aggregate).hash(state),
        }
    }
}

impl<S: TaggedScheme> Clone for ConsensusPrivKey<S>
where
    S::SecretKey: Clone,
{
    fn clone(&self) -> Self {
        Self {
            bls: self.bls.clone(),
            slh_dsa: self.slh_dsa.clone(),
        }
    }
}

impl<S: TaggedScheme> Debug for ConsensusPrivKey<S>
where
    S::SecretKey: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConsensusPrivKey")
            .field("bls", &self.bls)
            .field("slh_dsa", &self.slh_dsa)
            .finish()
    }
}

impl<S: TaggedScheme> PartialEq for ConsensusPrivKey<S>
where
    S::SecretKey: PartialEq,
{
    fn eq(&self, other: &Self) -> bool {
        self.bls == other.bls && self.slh_dsa == other.slh_dsa
    }
}

impl<S: TaggedScheme> Eq for ConsensusPrivKey<S> where S::SecretKey: Eq {}

impl<S: TaggedScheme> Hash for ConsensusPrivKey<S>
where
    S::SecretKey: Hash,
{
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.bls.hash(state);
        self.slh_dsa.hash(state);
    }
}

fn malformed(tag: String, error: impl Display) -> ConsensusDecodeError {
    ConsensusDecodeError::Malformed {
        tag,
        reason: error.to_string(),
    }
}
