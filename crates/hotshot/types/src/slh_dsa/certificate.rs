//! A certificate of SLH-DSA signatures.
//!
//! SLH-DSA signatures do not aggregate, so a certificate lists one signature for each signer.

use std::{collections::BTreeMap, marker::PhantomData};

use alloy_primitives::U256;
use bincode::Options;
use bitvec::prelude::*;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use sha2::{Digest, Sha256};
use tagged_base64::TaggedBase64;

use super::{Error, ParameterSet, PublicKey, Signature, tagged, untagged};
use crate::{stake_table::StakeTableEntry, utils::bincode_opts};

/// Signatures of one message by members of a stake table.
///
/// It holds one bit for each stake table entry, set if that entry signed, and one signature for
/// each set bit, in the order of the bits.
///
/// It serializes as the pair of a [`TaggedBase64`] and the signer bits, which is the shape of a
/// BLS certificate, so a reader can tell the two schemes apart by the tag. The value under the
/// tag is the signatures joined end to end.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Certificate<P: ParameterSet> {
    signatures: Vec<Signature<P>>,
    /// Every commitment of the certificate reads it, and a leaf commits to its certificate each
    /// time the leaf is committed to, so it is computed once, when the certificate is built.
    digest: CertificateDigest<P>,
}

/// What a [`Certificate`] commits to: who signed, and a digest of their signatures.
///
/// It stands in for a certificate whose signatures are no longer kept, under the same commitment.
/// It holds no signature to verify, so it has no `check`.
///
/// Its encoding is the pair a certificate has, under a tag of its own. The value under the tag is
/// the digest.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CertificateDigest<P: ParameterSet> {
    signers: BitVec,
    signatures_digest: SignaturesDigest,
    set: PhantomData<P>,
}

/// SHA-256 of a certificate's signatures, joined end to end.
///
/// It names the signatures that are stored apart from their certificate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SignaturesDigest(pub [u8; 32]);

/// Signatures taken out of certificates, each certificate's joined end to end, under their digest.
///
/// Nothing here ties a digest to its signatures. [`CertificateDigest::restore`] checks them.
pub type StrippedSignatures = BTreeMap<SignaturesDigest, Vec<u8>>;

/// The stake table a certificate is assembled for and checked against.
#[derive(Clone, Copy, Debug)]
pub struct CertificateParams<'a, P: ParameterSet> {
    /// The stake table, in the order of the certificate's signer bits.
    pub entries: &'a [StakeTableEntry<PublicKey<P>>],
    /// The stake that the signers must hold together.
    pub threshold: U256,
}

/// Why a certificate could not be assembled, or does not hold.
#[derive(Debug, thiserror::Error)]
pub enum CertificateError {
    #[error("{signatures} signatures for {signers} signers")]
    SignatureCount { signatures: usize, signers: usize },
    #[error(transparent)]
    Tag(Error),
    #[error("{bytes} bytes are not a whole number of signatures of {signature_len} bytes")]
    SignaturesLength { bytes: usize, signature_len: usize },
    #[error("a signatures digest is 32 bytes, got {bytes}")]
    DigestLength { bytes: usize },
    #[error("the signatures are not the ones the certificate had")]
    DigestMismatch,
    #[error("signer index {index} is outside the stake table of {entries} entries")]
    SignerIndex { index: usize, entries: usize },
    #[error("{bits} signer bits for a stake table of {entries} entries")]
    SignerBits { bits: usize, entries: usize },
    #[error("a certificate has no signers")]
    NoSigners,
    #[error("the signers hold {stake} stake, below the threshold {threshold}")]
    BelowThreshold { stake: U256, threshold: U256 },
    #[error("the signature of stake table entry {entry} does not verify")]
    Signature {
        entry: usize,
        #[source]
        source: Error,
    },
}

impl<P: ParameterSet> Certificate<P> {
    /// The tag of a certificate's signatures in their [`TaggedBase64`] form.
    pub const TAG: &'static str = P::CERTIFICATE_TAG;

    /// Builds a certificate from `signatures`, each under its signer's index in the stake table
    /// of `params`.
    ///
    /// The certificate lists them in index order, and a verifier pairs each one with the key at
    /// its index. Taking them by index leaves no order for a caller to get wrong. The map is
    /// borrowed, as `SignatureKey::assemble` borrows it: copying the signatures of a certificate
    /// takes microseconds. The signatures themselves are not checked here.
    ///
    /// # Errors
    /// Fails if an index is outside the stake table, if there are no signatures, or if the
    /// signers hold less than the threshold.
    pub fn assemble(
        params: &CertificateParams<'_, P>,
        signatures: &BTreeMap<usize, Signature<P>>,
    ) -> Result<Self, CertificateError> {
        let entries = params.entries.len();
        let mut signers = bitvec![0; entries];
        for &index in signatures.keys() {
            if index >= entries {
                return Err(CertificateError::SignerIndex { index, entries });
            }
            signers.set(index, true);
        }
        let certificate = Self::new(signers, signatures.values().cloned().collect())?;
        certificate.stake(params)?;
        Ok(certificate)
    }

    /// Checks that there are signers, that they hold the threshold stake and that each of them
    /// signed `message`.
    ///
    /// Returns the stake of the signers.
    pub fn check(
        &self,
        params: &CertificateParams<'_, P>,
        message: &[u8],
    ) -> Result<U256, CertificateError> {
        // The stake comes first: it is cheap, and it rejects a certificate before any signature
        // is checked.
        let stake = self.stake(params)?;
        let signers = self
            .signers()
            .iter_ones()
            .map(|entry| (entry, &params.entries[entry]));
        for ((entry, member), signature) in signers.zip(&self.signatures) {
            member
                .stake_key
                .verify(message, signature)
                .map_err(|source| CertificateError::Signature { entry, source })?;
        }
        Ok(stake)
    }

    /// Which stake table entries signed, one bit per entry.
    pub fn signers(&self) -> &BitSlice {
        self.digest.signers()
    }

    /// The signatures, in the order of the set signer bits.
    pub fn signatures(&self) -> &[Signature<P>] {
        &self.signatures
    }

    /// The certificate without its signatures, under the same commitment.
    pub fn digest(&self) -> &CertificateDigest<P> {
        &self.digest
    }

    /// The bytes a certificate commitment covers: those of its [`CertificateDigest`].
    pub fn commitment_bytes(&self) -> Vec<u8> {
        self.digest.commitment_bytes()
    }

    /// The signatures joined end to end, as the certificate's tagged value holds them.
    pub(crate) fn joined_signatures(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.signatures.len() * P::SIGNATURE_LEN);
        for signature in &self.signatures {
            bytes.extend_from_slice(signature.as_bytes());
        }
        bytes
    }

    /// SHA-256 of the signatures, joined end to end.
    pub(crate) fn signatures_digest(&self) -> &[u8; 32] {
        &self.digest.signatures_digest.0
    }

    /// The certificate of `signers` whose signatures `bytes` holds, joined end to end.
    pub(crate) fn from_joined_signatures(
        signers: BitVec,
        bytes: &[u8],
    ) -> Result<Self, CertificateError> {
        // A chunk fails to parse only if it is short, and only the last one of a value whose
        // length is not a multiple of a signature's is short.
        let signatures = bytes
            .chunks(P::SIGNATURE_LEN)
            .map(Signature::try_from)
            .collect::<Result<_, _>>()
            .map_err(|_| CertificateError::SignaturesLength {
                bytes: bytes.len(),
                signature_len: P::SIGNATURE_LEN,
            })?;
        Self::new(signers, signatures)
    }

    /// The only way to build a certificate, so every certificate has one signature for each
    /// signer.
    pub(crate) fn new(
        signers: BitVec,
        signatures: Vec<Signature<P>>,
    ) -> Result<Self, CertificateError> {
        let count = signers.count_ones();
        if signatures.len() != count {
            return Err(CertificateError::SignatureCount {
                signatures: signatures.len(),
                signers: count,
            });
        }
        // The signatures of one parameter set have one length, so joining them end to end is
        // unambiguous.
        let mut digest = Sha256::new();
        for signature in &signatures {
            digest.update(signature.as_bytes());
        }
        Ok(Self {
            signatures,
            digest: CertificateDigest {
                signers,
                signatures_digest: SignaturesDigest(digest.finalize().into()),
                set: PhantomData,
            },
        })
    }

    /// The stake of the signers, if the certificate fits the stake table, has a signer and meets
    /// the threshold.
    ///
    /// A zero threshold alone would let a certificate of no signatures through, for any message.
    /// A BLS certificate of no signatures is rejected too.
    fn stake(&self, params: &CertificateParams<'_, P>) -> Result<U256, CertificateError> {
        let signers = self.signers();
        if signers.len() != params.entries.len() {
            return Err(CertificateError::SignerBits {
                bits: signers.len(),
                entries: params.entries.len(),
            });
        }
        if signers.not_any() {
            return Err(CertificateError::NoSigners);
        }
        let stake = signers.iter_ones().fold(U256::ZERO, |stake, entry| {
            stake + params.entries[entry].stake_amount
        });
        if stake < params.threshold {
            return Err(CertificateError::BelowThreshold {
                stake,
                threshold: params.threshold,
            });
        }
        Ok(stake)
    }
}

impl<P: ParameterSet> CertificateDigest<P> {
    /// The tag of the signatures digest in its [`TaggedBase64`] form.
    pub const TAG: &'static str = P::CERTIFICATE_DIGEST_TAG;

    /// Which stake table entries signed, one bit per entry.
    pub fn signers(&self) -> &BitSlice {
        &self.signers
    }

    /// The bytes a certificate commitment covers: the signer bits and a SHA-256 digest of the
    /// signatures.
    ///
    /// They reach every leaf commitment, so they are a consensus rule. Every commitment copies
    /// and hashes them, which is why a digest stands in for the signatures: the result has one
    /// small size for any parameter set, and the signatures are hashed once for the certificate,
    /// not once for each commitment. The layout is the BLS certificate's up to the last label,
    /// which differs so that the two schemes never give the same bytes.
    pub fn commitment_bytes(&self) -> Vec<u8> {
        let signers = bincode_opts()
            .serialize(&self.signers.as_bitslice())
            .expect("signer bits serialize into a vector");
        [
            b"Yes".as_slice(),
            b"bitvec proof",
            &signers,
            b"slh-dsa signatures digest",
            &self.signatures_digest.0,
        ]
        .concat()
    }

    /// The digest of the signatures this stands in for.
    pub fn signatures_digest(&self) -> SignaturesDigest {
        self.signatures_digest
    }

    /// The certificate this stands in for, from its signatures joined end to end.
    ///
    /// The signatures are compared with the digest. They are not verified, as this does not know
    /// the keys of the signers.
    ///
    /// # Errors
    /// Fails if `signatures` are not the ones the certificate had.
    pub fn restore(&self, signatures: &[u8]) -> Result<Certificate<P>, CertificateError> {
        let certificate = Certificate::from_joined_signatures(self.signers.clone(), signatures)?;
        if certificate.digest != *self {
            return Err(CertificateError::DigestMismatch);
        }
        Ok(certificate)
    }
}

impl<P: ParameterSet> From<&Certificate<P>> for (TaggedBase64, BitVec) {
    fn from(certificate: &Certificate<P>) -> Self {
        (
            tagged(Certificate::<P>::TAG, &certificate.joined_signatures()),
            certificate.digest.signers.clone(),
        )
    }
}

impl<P: ParameterSet> TryFrom<(TaggedBase64, BitVec)> for Certificate<P> {
    type Error = CertificateError;

    fn try_from((signatures, signers): (TaggedBase64, BitVec)) -> Result<Self, Self::Error> {
        let bytes = untagged(Self::TAG, &signatures).map_err(CertificateError::Tag)?;
        Self::from_joined_signatures(signers, bytes)
    }
}

impl<P: ParameterSet> From<&CertificateDigest<P>> for (TaggedBase64, BitVec) {
    fn from(digest: &CertificateDigest<P>) -> Self {
        (
            tagged(CertificateDigest::<P>::TAG, &digest.signatures_digest.0),
            digest.signers.clone(),
        )
    }
}

impl<P: ParameterSet> TryFrom<(TaggedBase64, BitVec)> for CertificateDigest<P> {
    type Error = CertificateError;

    fn try_from((digest, signers): (TaggedBase64, BitVec)) -> Result<Self, Self::Error> {
        let bytes = untagged(Self::TAG, &digest).map_err(CertificateError::Tag)?;
        let signatures_digest = bytes
            .try_into()
            .map(SignaturesDigest)
            .map_err(|_| CertificateError::DigestLength { bytes: bytes.len() })?;
        Ok(Self {
            signers,
            signatures_digest,
            set: PhantomData,
        })
    }
}

impl<P: ParameterSet> Serialize for Certificate<P> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        <(TaggedBase64, BitVec)>::from(self).serialize(serializer)
    }
}

impl<'de, P: ParameterSet> Deserialize<'de> for Certificate<P> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let pair = <(TaggedBase64, BitVec)>::deserialize(deserializer)?;
        Self::try_from(pair).map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::hex;
    use tagged_base64::Tb64Error;

    use super::*;
    use crate::{
        consensus_signature::ConsensusSignature,
        signature_key::{BLSPubKey, BLSSignature},
        slh_dsa::{SecretKey, Sha2_128f, Sha2_256f, Shake128f},
        traits::signature_key::{SchemeId, SignatureKey},
    };

    /// A fast parameter set: the certificate logic does not depend on the set.
    type P = Sha2_128f;

    const TAG: &str = Certificate::<P>::TAG;
    const MESSAGE: &[u8] = b"slh-dsa certificate test message";
    const STAKES: [u8; 4] = [3, 5, 7, 2];

    #[test]
    fn check_accepts_signers_at_the_threshold() {
        let table = Table::new();
        let certificate = Certificate::assemble(&table.params(12), &table.sign(&[1, 2])).unwrap();

        assert_eq!(certificate.signers(), bits![0, 1, 1, 0]);
        assert_eq!(certificate.signatures().len(), 2);
        let stake = certificate.check(&table.params(12), MESSAGE).unwrap();
        assert_eq!(stake, U256::from(12));
    }

    #[test]
    fn check_rejects_another_message() {
        let table = Table::new();
        let certificate = Certificate::assemble(&table.params(12), &table.sign(&[1, 2])).unwrap();

        let result = certificate.check(&table.params(12), b"another message");
        assert!(
            matches!(result, Err(CertificateError::Signature { entry: 1, .. })),
            "{result:?}"
        );
    }

    /// A verifier pairs the n-th signature with the n-th set bit. `assemble` cannot put them out
    /// of order, so the swapped certificate comes off the wire.
    #[test]
    fn check_rejects_signatures_out_of_signer_order() {
        let table = Table::new();
        let signatures = table.sign(&[1, 2]);
        let swapped = [signatures[&2].as_bytes(), signatures[&1].as_bytes()].concat();
        let certificate =
            Certificate::<P>::try_from(pair(TAG, &swapped, bits![0, 1, 1, 0])).unwrap();

        let result = certificate.check(&table.params(12), MESSAGE);
        assert!(
            matches!(result, Err(CertificateError::Signature { entry: 1, .. })),
            "{result:?}"
        );

        // The same signatures in signer order verify, so the order is what is rejected.
        let in_order = Certificate::assemble(&table.params(12), &signatures).unwrap();
        in_order.check(&table.params(12), MESSAGE).unwrap();
    }

    /// The votes arrive in any order, and the order they enter the map in does not reach the
    /// certificate.
    #[test]
    fn assemble_orders_signatures_by_signer_index() {
        let table = Table::new();
        let ascending = table.sign(&[1, 2, 3]);
        let mut descending = BTreeMap::new();
        for index in [3, 2, 1] {
            descending.insert(index, ascending[&index].clone());
        }
        let in_order: Vec<_> = [1, 2, 3].map(|index| ascending[&index].clone()).into();

        let certificate = Certificate::assemble(&table.params(14), &descending).unwrap();

        assert_eq!(certificate.signers(), bits![0, 1, 1, 1]);
        assert_eq!(certificate.signatures(), in_order);
        assert_eq!(
            certificate,
            Certificate::assemble(&table.params(14), &ascending).unwrap()
        );
        let stake = certificate.check(&table.params(14), MESSAGE).unwrap();
        assert_eq!(stake, U256::from(14));
    }

    /// A signature by a key outside the stake table does not count for the entry it claims.
    #[test]
    fn check_rejects_a_signature_by_another_key() {
        let table = Table::new();
        let outsider = SecretKey::<P>::generate().unwrap().sign(MESSAGE).unwrap();
        let mut signatures = table.sign(&[1, 2]);
        signatures.insert(2, outsider);
        let certificate = Certificate::assemble(&table.params(12), &signatures).unwrap();

        let result = certificate.check(&table.params(12), MESSAGE);
        assert!(
            matches!(result, Err(CertificateError::Signature { entry: 2, .. })),
            "{result:?}"
        );
    }

    #[test]
    fn stake_below_the_threshold_is_rejected() {
        let table = Table::new();

        let result = Certificate::assemble(&table.params(13), &table.sign(&[1, 2]));
        assert!(
            matches!(&result, Err(CertificateError::BelowThreshold { stake, threshold })
                if *stake == U256::from(12) && *threshold == U256::from(13)),
            "{result:?}"
        );

        // A certificate that met one threshold is checked against another.
        let certificate = Certificate::assemble(&table.params(12), &table.sign(&[1, 2])).unwrap();
        let result = certificate.check(&table.params(13), MESSAGE);
        assert!(
            matches!(result, Err(CertificateError::BelowThreshold { .. })),
            "{result:?}"
        );
    }

    /// One group of a timeout certificate is checked against a zero threshold, which no signers
    /// at all would meet.
    #[test]
    fn a_certificate_without_signers_is_rejected() {
        let table = Table::new();

        let result = Certificate::<P>::assemble(&table.params(0), &BTreeMap::new());
        assert!(
            matches!(result, Err(CertificateError::NoSigners)),
            "{result:?}"
        );

        // `assemble` builds none, so the empty certificate comes off the wire.
        let empty = Certificate::<P>::try_from(pair(TAG, &[], bits![0, 0, 0, 0])).unwrap();
        let result = empty.check(&table.params(0), MESSAGE);
        assert!(
            matches!(result, Err(CertificateError::NoSigners)),
            "{result:?}"
        );

        // One signer meets the zero threshold, so the missing signers are what is rejected.
        let one = Certificate::assemble(&table.params(0), &table.sign(&[1])).unwrap();
        one.check(&table.params(0), MESSAGE).unwrap();
    }

    #[test]
    fn assemble_rejects_a_signer_index_outside_the_stake_table() {
        let table = Table::new();

        for outside in [4, 5, usize::MAX] {
            let mut signatures = table.sign(&[1, 2]);
            let signature = signatures.remove(&2).unwrap();
            signatures.insert(outside, signature);

            let result = Certificate::assemble(&table.params(0), &signatures);
            assert!(
                matches!(result, Err(CertificateError::SignerIndex { index, entries: 4 })
                    if index == outside),
                "{result:?}"
            );
        }
    }

    /// A certificate of one stake table is checked against a shorter one.
    #[test]
    fn check_rejects_a_shorter_stake_table() {
        let table = Table::new();
        let certificate = Certificate::assemble(&table.params(12), &table.sign(&[1, 2])).unwrap();
        let shorter = CertificateParams {
            entries: &table.entries[..3],
            threshold: U256::from(12),
        };
        let result = certificate.check(&shorter, MESSAGE);
        assert!(
            matches!(
                result,
                Err(CertificateError::SignerBits {
                    bits: 4,
                    entries: 3
                })
            ),
            "{result:?}"
        );
    }

    /// A certificate with fewer signer bits than the stake table has entries. Its signers hold
    /// the threshold in both tables, so the length is what is rejected.
    #[test]
    fn check_rejects_a_longer_stake_table() {
        let table = Table::new();
        let shorter = CertificateParams {
            entries: &table.entries[..3],
            threshold: U256::from(12),
        };
        let certificate = Certificate::assemble(&shorter, &table.sign(&[1, 2])).unwrap();
        certificate.check(&shorter, MESSAGE).unwrap();

        let result = certificate.check(&table.params(12), MESSAGE);
        assert!(
            matches!(
                result,
                Err(CertificateError::SignerBits {
                    bits: 3,
                    entries: 4
                })
            ),
            "{result:?}"
        );
    }

    #[test]
    fn serde_round_trips() {
        let table = Table::new();
        let certificate = Certificate::assemble(&table.params(12), &table.sign(&[1, 2])).unwrap();

        let bytes = bincode::serialize(&certificate).unwrap();
        let decoded: Certificate<P> = bincode::deserialize(&bytes).unwrap();
        assert_eq!(decoded, certificate);
        decoded.check(&table.params(12), MESSAGE).unwrap();

        let json = serde_json::to_string(&certificate).unwrap();
        assert_eq!(
            serde_json::from_str::<Certificate<P>>(&json).unwrap(),
            certificate
        );
    }

    /// The encoding the consensus certificate enum reads: it takes the pair apart and picks the
    /// scheme by the tag.
    #[test]
    fn serializes_as_a_tagged_pair_of_signatures_and_signers() {
        let certificate = filler_certificate(bits![0, 1, 1, 0], &[1, 2]);
        let pair = pair(TAG, &filler_bytes(&[1, 2]), bits![0, 1, 1, 0]);

        assert_eq!(TAG, "SLH_DSA_SHA2_128F_QC");
        assert_eq!(<(TaggedBase64, BitVec)>::from(&certificate), pair);
        assert_eq!(Certificate::try_from(pair.clone()).unwrap(), certificate);
        assert_eq!(
            bincode::serialize(&certificate).unwrap(),
            bincode::serialize(&pair).unwrap()
        );
        assert_eq!(
            serde_json::to_string(&certificate).unwrap(),
            serde_json::to_string(&pair).unwrap()
        );
    }

    #[test]
    fn deserialize_rejects_another_tag() {
        let error = rejection(pair(
            Signature::<P>::TAG,
            &filler_bytes(&[1, 2]),
            bits![0, 1, 1, 0],
        ));
        assert!(
            matches!(
                &error,
                CertificateError::Tag(Error::Tag { expected: TAG, actual })
                    if actual == Signature::<P>::TAG
            ),
            "{error:?}"
        );
    }

    /// SHA2-128f and SHAKE-128f signatures have one length, so only the tag tells their
    /// certificates apart.
    #[test]
    fn deserialize_rejects_a_certificate_of_another_parameter_set() {
        let certificate = filler_certificate(bits![0, 1, 1, 0], &[1, 2]);
        assert_eq!(P::SIGNATURE_LEN, Shake128f::SIGNATURE_LEN);

        let bytes = bincode::serialize(&certificate).unwrap();
        let error = bincode::deserialize::<Certificate<Shake128f>>(&bytes).unwrap_err();
        assert_eq!(
            error.to_string(),
            "expected the tag SLH_DSA_SHAKE_128F_QC, got SLH_DSA_SHA2_128F_QC"
        );
    }

    #[test]
    fn deserialize_rejects_a_partial_signature() {
        let whole = filler_bytes(&[1, 2]);

        for len in [whole.len() - 1, whole.len() + 1, 1] {
            let bytes: Vec<u8> = whole.iter().copied().cycle().take(len).collect();
            let error = rejection(pair(TAG, &bytes, bits![0, 1, 1, 0]));
            assert!(
                matches!(error, CertificateError::SignaturesLength { bytes, signature_len }
                    if bytes == len && signature_len == P::SIGNATURE_LEN),
                "length {len}: {error:?}"
            );
        }
    }

    /// A certificate off the wire has one signature for each signer, as an assembled one has by
    /// construction.
    #[test]
    fn deserialize_rejects_a_wrong_signature_count() {
        for fills in [&[][..], &[1], &[1, 2, 3]] {
            let error = rejection(pair(TAG, &filler_bytes(fills), bits![0, 1, 1, 0]));
            assert!(
                matches!(error, CertificateError::SignatureCount { signatures, signers: 2 }
                    if signatures == fills.len()),
                "{error:?}"
            );
        }

        // The same encoding with the right count decodes, so the count is what is rejected.
        let pair = pair(TAG, &filler_bytes(&[1, 2]), bits![0, 1, 1, 0]);
        let bytes = bincode::serialize(&pair).unwrap();
        assert!(bincode::deserialize::<Certificate<P>>(&bytes).is_ok());
    }

    /// A reader of one scheme fails on a certificate of the other by its tag, and does not
    /// misread it. A binary from before SLH-DSA is such a reader.
    #[test]
    fn bls_and_slh_dsa_certificates_do_not_decode_as_each_other() {
        let signers: BitVec = bits![0, 1, 1, 0].into();
        let (_, bls_key) = BLSPubKey::generated_from_seed_indexed([0; 32], 0);
        let ConsensusSignature::Bls(bls_signature) =
            BLSPubKey::sign(&bls_key, MESSAGE, SchemeId::Bls).unwrap()
        else {
            panic!("a BLS key signs in the BLS form");
        };
        let bls = (bls_signature, signers.clone());
        let slh_dsa = filler_certificate(&signers, &[1, 2]);

        let bytes = bincode::serialize(&bls).unwrap();
        assert_eq!(
            bincode::deserialize::<(BLSSignature, BitVec)>(&bytes).unwrap(),
            bls
        );
        let error = bincode::deserialize::<Certificate<P>>(&bytes).unwrap_err();
        assert_eq!(
            error.to_string(),
            "expected the tag SLH_DSA_SHA2_128F_QC, got BLS_SIG"
        );

        let bytes = bincode::serialize(&slh_dsa).unwrap();
        let error = bincode::deserialize::<(BLSSignature, BitVec)>(&bytes).unwrap_err();
        assert_eq!(error.to_string(), Tb64Error::InvalidTag.to_string());
    }

    /// The commitment bytes are a consensus rule, so they are pinned for a fixed certificate.
    #[test]
    fn commitment_bytes_are_pinned() {
        let certificate = filler_certificate(bits![0, 1, 1, 0], &[1, 2]);
        let signers = bincode_opts().serialize(bits![0, 1, 1, 0]).unwrap();
        let digest = Sha256::digest(filler_bytes(&[1, 2]));
        let expected = [
            b"Yes".as_slice(),
            b"bitvec proof",
            &signers,
            b"slh-dsa signatures digest",
            &digest,
        ]
        .concat();

        let bytes = certificate.commitment_bytes();
        assert_eq!(bytes, expected);
        assert_eq!(bytes.len(), 125);
        // The same bytes from outside this crate: the signer bits as bincode lays them out, and
        // the digest from `sha256sum`.
        assert_eq!(
            hex::encode(&bytes),
            concat!(
                "596573",
                "6269747665632070726f6f66",
                "1300000000000000",
                "6269747665633a3a6f726465723a3a4c736230",
                "4000",
                "0400000000000000",
                "0100000000000000",
                "0600000000000000",
                "736c682d647361207369676e61747572657320646967657374",
                "91379c0f6f7750d09bf4eeec2a56cbf4fef7c266f1f6c1087e0b0dec8b8b81e0",
            )
        );
    }

    /// Every certificate commitment copies and hashes these bytes, so they stay small whatever
    /// the length of a signature. The largest parameter set has signatures of 49856 bytes.
    #[test]
    fn commitment_bytes_do_not_grow_with_the_signatures() {
        let signatures =
            [1, 2].map(|fill| vec![fill; Sha2_256f::SIGNATURE_LEN].try_into().unwrap());
        let largest =
            Certificate::<Sha2_256f>::new(bits![0, 1, 1, 0].into(), signatures.into()).unwrap();
        let smaller = filler_certificate(bits![0, 1, 1, 0], &[1, 2]);

        assert_eq!(
            largest.commitment_bytes().len(),
            smaller.commitment_bytes().len()
        );
    }

    #[test]
    fn commitment_bytes_cover_the_signatures_their_order_and_the_signers() {
        let certificate = filler_certificate(bits![0, 1, 1, 0], &[1, 2]);
        let bytes = certificate.commitment_bytes();
        assert_eq!(bytes, certificate.clone().commitment_bytes());

        let mut signatures = filler_bytes(&[1, 2]);
        *signatures.last_mut().unwrap() ^= 0x01;
        let one_byte_off =
            Certificate::<P>::try_from(pair(TAG, &signatures, bits![0, 1, 1, 0])).unwrap();
        assert_ne!(one_byte_off.commitment_bytes(), bytes);

        let swapped = filler_certificate(bits![0, 1, 1, 0], &[2, 1]);
        assert_ne!(swapped.commitment_bytes(), bytes);

        for signers in [bits![1, 0, 1, 0], bits![0, 1, 1, 0, 0]] {
            let other_signers = filler_certificate(signers, &[1, 2]);
            assert_ne!(other_signers.commitment_bytes(), bytes, "{signers}");
        }
    }

    /// A certificate of signatures of filler bytes, one for each of `fills`. Nothing but `check`
    /// looks into a signature.
    fn filler_certificate(signers: &BitSlice, fills: &[u8]) -> Certificate<P> {
        let signatures = fills
            .iter()
            .map(|&fill| vec![fill; P::SIGNATURE_LEN].try_into().unwrap())
            .collect();
        Certificate::new(signers.into(), signatures).unwrap()
    }

    /// The signatures of [`filler_certificate`], joined end to end.
    fn filler_bytes(fills: &[u8]) -> Vec<u8> {
        fills
            .iter()
            .flat_map(|&fill| vec![fill; P::SIGNATURE_LEN])
            .collect()
    }

    /// The encoding of a certificate, built by hand.
    fn pair(tag: &str, signatures: &[u8], signers: &BitSlice) -> (TaggedBase64, BitVec) {
        (TaggedBase64::new(tag, signatures).unwrap(), signers.into())
    }

    /// Why `pair` does not parse. Bincode rejects it with the same error.
    fn rejection(pair: (TaggedBase64, BitVec)) -> CertificateError {
        let bytes = bincode::serialize(&pair).unwrap();
        let decoded = bincode::deserialize::<Certificate<P>>(&bytes).unwrap_err();
        let error = Certificate::<P>::try_from(pair).unwrap_err();
        assert_eq!(decoded.to_string(), error.to_string());
        error
    }

    /// A stake table of four members, with their secret keys.
    struct Table {
        keys: Vec<SecretKey<P>>,
        entries: Vec<StakeTableEntry<PublicKey<P>>>,
    }

    impl Table {
        fn new() -> Self {
            let keys: Vec<_> = STAKES
                .iter()
                .map(|_| SecretKey::<P>::generate().unwrap())
                .collect();
            let entries = keys
                .iter()
                .zip(STAKES)
                .map(|(key, stake)| StakeTableEntry {
                    stake_key: key.public_key(),
                    stake_amount: U256::from(stake),
                })
                .collect();
            Self { keys, entries }
        }

        fn params(&self, threshold: u8) -> CertificateParams<'_, P> {
            CertificateParams {
                entries: &self.entries,
                threshold: U256::from(threshold),
            }
        }

        /// Signatures of `MESSAGE` by the members at `entries`, each under its member's index.
        fn sign(&self, entries: &[usize]) -> BTreeMap<usize, Signature<P>> {
            entries
                .iter()
                .map(|&entry| (entry, self.keys[entry].sign(MESSAGE).unwrap()))
                .collect()
        }
    }
}
