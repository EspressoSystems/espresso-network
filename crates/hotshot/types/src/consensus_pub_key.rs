//! The public key of consensus: a BLS key or an SLH-DSA key.
//!
//! The BLS form encodes to exactly the bytes a bare BLS key encodes to, so a node type can bind it
//! as its signature key without changing a stored or sent byte.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::{self, Debug, Display},
    hash::{Hash, Hasher},
    str::FromStr,
};

use alloy_primitives::U256;
use ark_serialize::SerializationError;
use bitvec::slice::BitSlice;
use jf_signature::SignatureError;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use tagged_base64::{Tagged, TaggedBase64};

use crate::{
    consensus_signature::{
        ConsensusDecodeError, ConsensusPrivKey, ConsensusQc, ConsensusSignature, malformed,
    },
    light_client::{CircuitField, ToFieldsLightClientCompat},
    qc::QcParams,
    signature_key::{BLSPubKey, assemble_bls, check_bls, sign_bls, verify_bls},
    slh_dsa::{
        CertificateError, CertificateParams, ConsensusParameterSet, ParameterSet, SignaturesDigest,
        SlhDsaPubKey, SlhDsaQc, SlhDsaSignature, StrippedSignatures,
    },
    stake_table::StakeTableEntry,
    traits::signature_key::{SchemeId, SignatureKey},
};

/// A consensus public key.
///
/// A key verifies only signatures and certificates of its own form. The forms are never equal,
/// also when one validator holds both keys.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ConsensusPubKey {
    Bls(BLSPubKey),
    SlhDsa(SlhDsaPubKey),
}

/// A certificate is checked against a stake table of one form, and the form decides the scheme.
impl SignatureKey for ConsensusPubKey {
    type PrivateKey = ConsensusPrivKey;
    type StakeTableEntry = StakeTableEntry<ConsensusPubKey>;
    type QcParams<'a> = QcParams<'a, ConsensusPubKey, ()>;
    type PureAssembledSignatureType = ConsensusSignature;
    type VerificationKeyType = Self;
    type QcType = ConsensusQc;
    type SignError = SignatureError;

    fn validate(&self, signature: &Self::PureAssembledSignatureType, data: &[u8]) -> bool {
        match (self, signature) {
            (Self::Bls(key), ConsensusSignature::Bls(_)) => key.validate(signature, data),
            (Self::SlhDsa(key), ConsensusSignature::SlhDsa(signature)) => {
                key.verify(data, signature).is_ok()
            },
            (Self::Bls(_), ConsensusSignature::SlhDsa(_))
            | (Self::SlhDsa(_), ConsensusSignature::Bls(_))
            | (_, ConsensusSignature::Dual(..) | ConsensusSignature::Placeholder) => false,
        }
    }

    fn placeholder_signature() -> Self::PureAssembledSignatureType {
        ConsensusSignature::Placeholder
    }

    fn is_placeholder(signature: &Self::PureAssembledSignatureType) -> bool {
        matches!(signature, ConsensusSignature::Placeholder)
    }

    fn sign_dual(
        private_key: &Self::PrivateKey,
        data: &[u8],
    ) -> Result<Self::PureAssembledSignatureType, Self::SignError> {
        let slh_dsa = sign_slh_dsa(private_key, data)?;
        let bls = sign_bls(private_key.bls(), data)?;
        Ok(ConsensusSignature::Dual(bls, slh_dsa))
    }

    fn validate_dual(
        &self,
        registered: &Self,
        signature: &Self::PureAssembledSignatureType,
        data: &[u8],
    ) -> bool {
        match (self, registered, signature) {
            (Self::Bls(key), Self::SlhDsa(registered), ConsensusSignature::Dual(bls, slh_dsa)) => {
                verify_bls(key, data, bls) && registered.verify(data, slh_dsa).is_ok()
            },
            _ => false,
        }
    }

    fn check_dual(
        real_qc_pp: &Self::QcParams<'_>,
        registered: &[Option<Self>],
        data: &[u8],
        qc: &Self::QcType,
    ) -> Result<(), SignatureError> {
        let (aggregate, certificate) = match qc {
            ConsensusQc::Dual(aggregate, certificate) => (aggregate, certificate),
            ConsensusQc::SlhDsaDigest(_) => return Err(digest_form()),
            ConsensusQc::Bls(..) | ConsensusQc::SlhDsa(_) => {
                return Err(SignatureError::ParameterError(
                    "the certificate is not a dual certificate".to_string(),
                ));
            },
        };
        let entries = real_qc_pp.stake_entries;
        if table_scheme(entries)? != SchemeId::Bls {
            return Err(form_mismatch("certificate"));
        }
        if registered.len() != entries.len() {
            return Err(SignatureError::ParameterError(format!(
                "{} registered keys for a stake table of {} entries",
                registered.len(),
                entries.len()
            )));
        }
        check_bls(
            &BLSPubKey::public_parameter(&bls_entries(entries)?, real_qc_pp.threshold),
            data,
            &(aggregate.clone(), certificate.signers().to_bitvec()),
        )?;
        // Every voter signs the same data, so a signer whose record names another signer's key
        // could count with a copy of that signer's SLH-DSA signature.
        let mut used = BTreeSet::new();
        let signers = certificate.signers().iter_ones();
        for (entry, signature) in signers.zip(certificate.signatures()) {
            let Some(Some(Self::SlhDsa(key))) = registered.get(entry) else {
                return Err(SignatureError::ParameterError(format!(
                    "stake table entry {entry} signed without a registered SLH-DSA key"
                )));
            };
            if !used.insert(key) {
                return Err(SignatureError::ParameterError(format!(
                    "stake table entry {entry} signed with the SLH-DSA key of another signer"
                )));
            }
            key.verify(data, signature).map_err(|err| {
                SignatureError::VerificationError(format!(
                    "the SLH-DSA signature of stake table entry {entry} does not verify: {err}"
                ))
            })?;
        }
        Ok(())
    }

    fn scheme(&self) -> SchemeId {
        match self {
            Self::Bls(_) => SchemeId::Bls,
            Self::SlhDsa(_) => SchemeId::SlhDsa,
        }
    }

    fn sign(
        private_key: &Self::PrivateKey,
        data: &[u8],
        scheme: SchemeId,
    ) -> Result<Self::PureAssembledSignatureType, Self::SignError> {
        match scheme {
            SchemeId::Bls => BLSPubKey::sign(private_key, data, SchemeId::Bls),
            SchemeId::SlhDsa => sign_slh_dsa(private_key, data).map(ConsensusSignature::SlhDsa),
        }
    }

    fn from_private(private_key: &Self::PrivateKey) -> Self {
        Self::Bls(BLSPubKey::from_private(private_key))
    }

    fn from_private_for(private_key: &Self::PrivateKey, scheme: SchemeId) -> Option<Self> {
        match scheme {
            SchemeId::Bls => Some(Self::from_private(private_key)),
            SchemeId::SlhDsa => private_key
                .slh_dsa()
                .map(|secret| Self::SlhDsa(secret.public_key())),
        }
    }

    fn to_bytes(&self) -> Vec<u8> {
        match self {
            Self::Bls(key) => key.to_bytes(),
            Self::SlhDsa(key) => key.as_bytes().to_vec(),
        }
    }

    /// The bytes carry no tag, so the length tells the forms apart: an SLH-DSA key of the
    /// consensus parameter set is shorter than a BLS key.
    fn from_bytes(bytes: &[u8]) -> Result<Self, SerializationError> {
        if bytes.len() == ConsensusParameterSet::PUBLIC_KEY_LEN {
            SlhDsaPubKey::try_from(bytes)
                .map(Self::SlhDsa)
                .map_err(|_| SerializationError::InvalidData)
        } else {
            BLSPubKey::from_bytes(bytes).map(Self::Bls)
        }
    }

    fn generated_from_seed_indexed(seed: [u8; 32], index: u64) -> (Self, Self::PrivateKey) {
        let (key, private_key) = BLSPubKey::generated_from_seed_indexed(seed, index);
        (Self::Bls(key), private_key)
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
        match (table_scheme(real_qc_pp.stake_entries)?, qc) {
            (SchemeId::Bls, ConsensusQc::Bls(..)) => BLSPubKey::check(
                &BLSPubKey::public_parameter(
                    &bls_entries(real_qc_pp.stake_entries)?,
                    real_qc_pp.threshold,
                ),
                data,
                qc,
            ),
            (SchemeId::SlhDsa, ConsensusQc::SlhDsa(certificate)) => {
                let entries = slh_dsa_entries(real_qc_pp.stake_entries)?;
                let params = CertificateParams {
                    entries: &entries,
                    threshold: real_qc_pp.threshold,
                };
                certificate
                    .check(&params, data)
                    .map(|_| ())
                    .map_err(certificate_error)
            },
            (_, ConsensusQc::SlhDsaDigest(_)) => Err(digest_form()),
            _ => Err(form_mismatch("certificate")),
        }
    }

    fn signers(
        real_qc_pp: &Self::QcParams<'_>,
        qc: &Self::QcType,
    ) -> Result<Vec<Self>, SignatureError> {
        match (table_scheme(real_qc_pp.stake_entries)?, qc) {
            (SchemeId::Bls, ConsensusQc::Bls(..) | ConsensusQc::Dual(..))
            | (SchemeId::SlhDsa, ConsensusQc::SlhDsa(_) | ConsensusQc::SlhDsaDigest(_)) => {
                signers_by_bits(real_qc_pp.stake_entries, qc.signer_bits())
            },
            _ => Err(form_mismatch("certificate")),
        }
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
        match table_scheme(real_qc_pp.stake_entries)? {
            SchemeId::Bls if signatures.values().any(is_dual) => {
                assemble_dual(real_qc_pp, signatures)
            },
            SchemeId::Bls => BLSPubKey::assemble(
                &BLSPubKey::public_parameter(
                    &bls_entries(real_qc_pp.stake_entries)?,
                    real_qc_pp.threshold,
                ),
                signatures,
            ),
            SchemeId::SlhDsa => {
                let entries = slh_dsa_entries(real_qc_pp.stake_entries)?;
                let params = CertificateParams {
                    entries: &entries,
                    threshold: real_qc_pp.threshold,
                };
                SlhDsaQc::assemble(&params, &slh_dsa_signatures(signatures)?)
                    .map(ConsensusQc::SlhDsa)
                    .map_err(certificate_error)
            },
        }
    }

    fn genesis_proposer_pk() -> Self {
        Self::Bls(BLSPubKey::genesis_proposer_pk())
    }

    fn to_verification_key(&self) -> Self::VerificationKeyType {
        *self
    }
}

impl From<BLSPubKey> for ConsensusPubKey {
    fn from(key: BLSPubKey) -> Self {
        Self::Bls(key)
    }
}

impl From<SlhDsaPubKey> for ConsensusPubKey {
    fn from(key: SlhDsaPubKey) -> Self {
        Self::SlhDsa(key)
    }
}

impl From<&ConsensusPubKey> for TaggedBase64 {
    fn from(key: &ConsensusPubKey) -> Self {
        match key {
            ConsensusPubKey::Bls(key) => key.into(),
            ConsensusPubKey::SlhDsa(key) => key.into(),
        }
    }
}

impl From<ConsensusPubKey> for TaggedBase64 {
    fn from(key: ConsensusPubKey) -> Self {
        (&key).into()
    }
}

impl TryFrom<&TaggedBase64> for ConsensusPubKey {
    type Error = ConsensusDecodeError;

    fn try_from(tagged: &TaggedBase64) -> Result<Self, Self::Error> {
        let tag = tagged.tag();
        if tag == BLSPubKey::tag() {
            BLSPubKey::try_from(tagged)
                .map(Self::Bls)
                .map_err(|err| malformed(tag, err))
        } else if tag == SlhDsaPubKey::TAG {
            SlhDsaPubKey::try_from(tagged)
                .map(Self::SlhDsa)
                .map_err(|err| malformed(tag, err))
        } else {
            Err(ConsensusDecodeError::UnknownTag(tag))
        }
    }
}

/// The [`TaggedBase64`] string, as for both bare keys.
impl Display for ConsensusPubKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", TaggedBase64::from(self))
    }
}

/// The [`TaggedBase64`] string, as for both bare keys, so logs name a key as they did.
impl Debug for ConsensusPubKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(self, f)
    }
}

/// A key hashes as its bare key, so what is derived from a BLS key's hash stays the same: the
/// mnemonic that names the sender of a message, for one. Keys of the two forms are never equal, so
/// they may hash alike.
impl Hash for ConsensusPubKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Self::Bls(key) => key.hash(state),
            Self::SlhDsa(key) => key.hash(state),
        }
    }
}

impl FromStr for ConsensusPubKey {
    type Err = ConsensusDecodeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_from(&TaggedBase64::parse(s)?)
    }
}

/// A BLS key serializes as its [`TaggedBase64`], so serializing both forms that way keeps the
/// bytes of a BLS key.
impl Serialize for ConsensusPubKey {
    fn serialize<Ser: Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        TaggedBase64::from(self).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ConsensusPubKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let tagged = TaggedBase64::deserialize(deserializer)?;
        Self::try_from(&tagged).map_err(D::Error::custom)
    }
}

impl ToFieldsLightClientCompat for ConsensusPubKey {
    const SIZE: usize = 3;

    fn to_fields(&self) -> Vec<CircuitField> {
        match self {
            Self::Bls(key) => key.to_fields(),
            Self::SlhDsa(key) => key.to_fields(),
        }
    }
}

/// The scheme of a stake table: the form of all its keys.
///
/// An empty table counts as BLS, so it behaves as a bare BLS table does. A table with both forms
/// is an error: a certificate holds signatures of one scheme, so the entries of the other form
/// could never be checked. `epoch_membership::stake_table_scheme`, which picks the scheme a node
/// signs with, takes the first key's form for such a table and only asserts in debug builds. The
/// two agree on every table of one form, which is what committees hold.
fn table_scheme(entries: &[StakeTableEntry<ConsensusPubKey>]) -> Result<SchemeId, SignatureError> {
    let mut schemes = entries.iter().map(|entry| entry.stake_key.scheme());
    let scheme = schemes.next().unwrap_or(SchemeId::Bls);
    if schemes.all(|other| other == scheme) {
        Ok(scheme)
    } else {
        Err(SignatureError::ParameterError(
            "a stake table holds keys of both forms".to_string(),
        ))
    }
}

/// The entries of a BLS table with their bare keys, for the BLS quorum certificate scheme.
fn bls_entries(
    entries: &[StakeTableEntry<ConsensusPubKey>],
) -> Result<Vec<StakeTableEntry<BLSPubKey>>, SignatureError> {
    bare_entries(entries, |key| match key {
        ConsensusPubKey::Bls(key) => Some(key),
        ConsensusPubKey::SlhDsa(_) => None,
    })
}

/// The entries of an SLH-DSA table with their bare keys, for the SLH-DSA certificate.
fn slh_dsa_entries(
    entries: &[StakeTableEntry<ConsensusPubKey>],
) -> Result<Vec<StakeTableEntry<SlhDsaPubKey>>, SignatureError> {
    bare_entries(entries, |key| match key {
        ConsensusPubKey::SlhDsa(key) => Some(key),
        ConsensusPubKey::Bls(_) => None,
    })
}

fn bare_entries<K>(
    entries: &[StakeTableEntry<ConsensusPubKey>],
    bare: impl Fn(ConsensusPubKey) -> Option<K>,
) -> Result<Vec<StakeTableEntry<K>>, SignatureError> {
    entries
        .iter()
        .map(|entry| {
            Ok(StakeTableEntry {
                stake_key: bare(entry.stake_key)
                    .ok_or_else(|| form_mismatch("stake table entry"))?,
                stake_amount: entry.stake_amount,
            })
        })
        .collect()
}

/// The keys of the entries whose bits are set, in table order.
fn signers_by_bits(
    entries: &[StakeTableEntry<ConsensusPubKey>],
    signers: &BitSlice,
) -> Result<Vec<ConsensusPubKey>, SignatureError> {
    if signers.len() != entries.len() {
        return Err(SignatureError::ParameterError(format!(
            "{} signer bits for a stake table of {} entries",
            signers.len(),
            entries.len()
        )));
    }
    Ok(signers
        .iter_ones()
        .map(|index| entries[index].stake_key)
        .collect())
}

fn slh_dsa_signatures(
    signatures: &BTreeMap<usize, ConsensusSignature>,
) -> Result<BTreeMap<usize, SlhDsaSignature>, SignatureError> {
    signatures
        .iter()
        .map(|(&index, signature)| match signature {
            ConsensusSignature::SlhDsa(signature) => Ok((index, signature.clone())),
            ConsensusSignature::Bls(_)
            | ConsensusSignature::Dual(..)
            | ConsensusSignature::Placeholder => Err(form_mismatch("signature")),
        })
        .collect()
}

fn is_dual(signature: &ConsensusSignature) -> bool {
    matches!(signature, ConsensusSignature::Dual(..))
}

/// A dual certificate over a BLS table: the BLS aggregate of the signatures' BLS halves, which
/// sets the signer bits and checks the stake, and their SLH-DSA halves in index order.
fn assemble_dual(
    real_qc_pp: &QcParams<'_, ConsensusPubKey, ()>,
    signatures: &BTreeMap<usize, ConsensusSignature>,
) -> Result<ConsensusQc, SignatureError> {
    let mut bls = BTreeMap::new();
    let mut slh_dsa = Vec::with_capacity(signatures.len());
    for (&index, signature) in signatures {
        let ConsensusSignature::Dual(bls_half, slh_dsa_half) = signature else {
            return Err(SignatureError::ParameterError(
                "a dual certificate needs dual signatures only".to_string(),
            ));
        };
        bls.insert(index, bls_half.clone());
        slh_dsa.push(slh_dsa_half.clone());
    }
    let entries = bls_entries(real_qc_pp.stake_entries)?;
    let params = BLSPubKey::public_parameter(&entries, real_qc_pp.threshold);
    let (aggregate, signers) = assemble_bls(&params, &bls)?;
    let certificate = SlhDsaQc::new(signers, slh_dsa).map_err(certificate_error)?;
    Ok(ConsensusQc::Dual(aggregate, certificate))
}

/// `private_key`'s SLH-DSA signature over `data`.
fn sign_slh_dsa(
    private_key: &ConsensusPrivKey,
    data: &[u8],
) -> Result<SlhDsaSignature, SignatureError> {
    let secret = private_key.slh_dsa().ok_or_else(|| {
        SignatureError::ParameterError("the private key holds no SLH-DSA secret".to_string())
    })?;
    secret
        .sign(data)
        .map_err(|err| SignatureError::ParameterError(err.to_string()))
}

fn certificate_error(error: CertificateError) -> SignatureError {
    match error {
        CertificateError::Signature { .. } => SignatureError::VerificationError(error.to_string()),
        _ => SignatureError::ParameterError(error.to_string()),
    }
}

fn form_mismatch(what: &str) -> SignatureError {
    SignatureError::ParameterError(format!("the {what} is not of the stake table's key form"))
}

/// Of a certificate that may be genuine but holds nothing to check, unlike a mismatched one.
fn digest_form() -> SignatureError {
    SignatureError::ParameterError(
        "the certificate is in digest form and holds no signatures to check".to_string(),
    )
}
