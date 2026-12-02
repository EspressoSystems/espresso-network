//! A signature scheme with certificates, apart from the use consensus makes of it.

use std::{fmt::Debug, hash::Hash};

use alloy_primitives::U256;
use bitvec::prelude::*;

/// A signature scheme whose signatures of one message combine into an aggregate.
///
/// A scheme knows keys, signatures and stake. It knows no epoch, protocol version or node: the
/// caller picks the scheme and the stake table.
pub trait Scheme: Sized {
    type PublicKey: Clone + Debug + Eq + Hash + Send + Sync;
    type SecretKey: Send + Sync;
    type Signature: Clone + Debug + Eq + Hash + Send + Sync;

    /// The signatures of several stake table entries over one message, with one bit for each
    /// entry that says whether it signed.
    type Aggregate: Clone + Debug + Eq + Hash + Send + Sync;

    /// A public key with its stake, in the form the scheme's stake tables hold.
    ///
    /// Each scheme keeps the entry type it already checks certificates against, so a stake table
    /// is borrowed and not rebuilt for a call.
    type StakeEntry: Clone + Debug + Send + Sync;

    /// Why a signature could not be made or does not verify.
    type Error: std::error::Error + Send + Sync + 'static;

    /// Why an aggregate could not be built or does not verify.
    type AggregateError: std::error::Error + Send + Sync + 'static;

    fn sign(key: &Self::SecretKey, message: &[u8]) -> Result<Self::Signature, Self::Error>;

    /// Checks that `signature` signs `message` under `key`.
    ///
    /// A valid signature shows only that the holder of `key` signed. Whether the key has stake is
    /// the caller's question.
    fn verify(
        key: &Self::PublicKey,
        message: &[u8],
        signature: &Self::Signature,
    ) -> Result<(), Self::Error>;

    fn stake_entry(key: Self::PublicKey, stake: U256) -> Self::StakeEntry;

    /// Combines the signatures of the entries whose bit is set in `signers`.
    ///
    /// `signatures` holds one signature for each set bit, in ascending order of the bits. Any
    /// other number is an error. Another order is the caller's fault and goes unnoticed here: the
    /// aggregate may fail to verify. The signatures themselves are not checked.
    ///
    /// Fails if `signers` does not have one bit for each stake table entry, or if the signers
    /// hold less than the threshold.
    fn aggregate(
        table: &StakeTable<'_, Self>,
        signers: &BitSlice,
        signatures: Vec<Self::Signature>,
    ) -> Result<Self::Aggregate, Self::AggregateError>;

    /// Checks that the signers of `aggregate` hold the threshold stake of `table` and that each
    /// of them signed `message`.
    ///
    /// Returns the stake of the signers.
    fn verify_aggregate(
        table: &StakeTable<'_, Self>,
        message: &[u8],
        aggregate: &Self::Aggregate,
    ) -> Result<U256, Self::AggregateError>;

    /// Which stake table entries signed `aggregate`, one bit per entry.
    fn signer_bits(aggregate: &Self::Aggregate) -> &BitSlice;

    /// The bytes a certificate commitment covers for `aggregate`.
    ///
    /// They reach every leaf commitment, so they are a consensus rule and must not change for an
    /// aggregate that already exists. Each commitment copies and hashes them, so a scheme whose
    /// aggregate is large returns a digest of its signatures here, not the signatures.
    fn commitment_bytes(aggregate: &Self::Aggregate) -> Vec<u8>;
}

/// The stake table an aggregate is built for and verified against.
pub struct StakeTable<'a, S: Scheme> {
    /// The entries, in the order of an aggregate's signer bits.
    pub entries: &'a [S::StakeEntry],
    /// The stake that the signers must hold together.
    pub threshold: U256,
}

impl<S: Scheme> Clone for StakeTable<'_, S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S: Scheme> Copy for StakeTable<'_, S> {}

impl<S: Scheme> Debug for StakeTable<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StakeTable")
            .field("entries", &self.entries)
            .field("threshold", &self.threshold)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use jf_signature::bls_over_bn254::KeyPair;

    use super::*;
    use crate::{
        signature_key::Bls,
        slh_dsa::{SecretKey, Sha2_128f, SlhDsa},
    };

    /// The BLS certificate code takes a message of exactly 32 bytes.
    const MESSAGE: &[u8; 32] = b"scheme conformance test message.";
    const OTHER_MESSAGE: &[u8; 32] = b"another message of the same size";
    const STAKES: [u8; 4] = [3, 5, 7, 2];

    /// Runs each generic test against every scheme.
    macro_rules! for_each_scheme {
        ($($test:ident),* $(,)?) => {$(
            mod $test {
                use super::*;

                #[test]
                fn bls() {
                    super::$test::<Bls>();
                }

                #[test]
                fn slh_dsa() {
                    super::$test::<SlhDsa<Sha2_128f>>();
                }
            }
        )*};
    }

    for_each_scheme!(
        signature_verifies_under_its_key,
        verify_rejects_another_key_or_message,
        aggregate_in_signer_order_verifies,
        verify_aggregate_rejects_another_message,
        verify_aggregate_rejects_a_signature_by_another_key,
        stake_below_the_threshold_is_rejected,
        signature_count_must_match_the_signers,
        signer_bits_must_match_the_stake_table,
        signer_bits_are_those_aggregated,
        commitment_bytes_cover_the_signers_and_signatures,
    );

    fn signature_verifies_under_its_key<S: Keygen>() {
        let (key, public_key) = S::keypair();
        let signature = S::sign(&key, MESSAGE).unwrap();

        S::verify(&public_key, MESSAGE, &signature).unwrap();
    }

    fn verify_rejects_another_key_or_message<S: Keygen>() {
        let (key, public_key) = S::keypair();
        let (_, other_key) = S::keypair();
        let signature = S::sign(&key, MESSAGE).unwrap();
        S::verify(&public_key, MESSAGE, &signature).unwrap();

        assert!(S::verify(&other_key, MESSAGE, &signature).is_err());
        assert!(S::verify(&public_key, OTHER_MESSAGE, &signature).is_err());
    }

    /// The rule every scheme promises: signatures in the order of the set bits give an aggregate
    /// that verifies. BLS aggregation happens to accept any order, and SLH-DSA does not, so
    /// callers keep to this one.
    fn aggregate_in_signer_order_verifies<S: Keygen>() {
        let members = Members::<S>::new();
        let aggregate =
            S::aggregate(&members.table(12), bits![0, 1, 1, 0], members.sign(&[1, 2])).unwrap();

        let stake = S::verify_aggregate(&members.table(12), MESSAGE, &aggregate).unwrap();
        assert_eq!(stake, U256::from(12));
    }

    fn verify_aggregate_rejects_another_message<S: Keygen>() {
        let members = Members::<S>::new();
        let aggregate =
            S::aggregate(&members.table(12), bits![0, 1, 1, 0], members.sign(&[1, 2])).unwrap();

        assert!(S::verify_aggregate(&members.table(12), OTHER_MESSAGE, &aggregate).is_err());
    }

    /// A signature by a key outside the stake table does not count for the entry it stands for.
    fn verify_aggregate_rejects_a_signature_by_another_key<S: Keygen>() {
        let members = Members::<S>::new();
        let (outsider, _) = S::keypair();
        let mut signatures = members.sign(&[1, 2]);
        signatures[1] = S::sign(&outsider, MESSAGE).unwrap();
        let aggregate = S::aggregate(&members.table(12), bits![0, 1, 1, 0], signatures).unwrap();

        assert!(S::verify_aggregate(&members.table(12), MESSAGE, &aggregate).is_err());
    }

    fn stake_below_the_threshold_is_rejected<S: Keygen>() {
        let members = Members::<S>::new();

        let built = S::aggregate(&members.table(13), bits![0, 1, 1, 0], members.sign(&[1, 2]));
        assert!(built.is_err());

        // An aggregate that met one threshold is verified against a higher one.
        let aggregate =
            S::aggregate(&members.table(12), bits![0, 1, 1, 0], members.sign(&[1, 2])).unwrap();
        S::verify_aggregate(&members.table(12), MESSAGE, &aggregate).unwrap();
        assert!(S::verify_aggregate(&members.table(13), MESSAGE, &aggregate).is_err());
    }

    fn signature_count_must_match_the_signers<S: Keygen>() {
        let members = Members::<S>::new();

        for signed in [&[1][..], &[1, 2, 3]] {
            let built = S::aggregate(&members.table(0), bits![0, 1, 1, 0], members.sign(signed));
            assert!(built.is_err(), "{} signatures", signed.len());
        }
    }

    fn signer_bits_must_match_the_stake_table<S: Keygen>() {
        let members = Members::<S>::new();

        for signers in [bits![0, 1, 1], bits![0, 1, 1, 0, 0]] {
            let built = S::aggregate(&members.table(0), signers, members.sign(&[1, 2]));
            assert!(built.is_err(), "{} signer bits", signers.len());
        }

        // An aggregate of one stake table is verified against a shorter one.
        let aggregate =
            S::aggregate(&members.table(12), bits![0, 1, 1, 0], members.sign(&[1, 2])).unwrap();
        let shorter = StakeTable::<S> {
            entries: &members.entries[..3],
            threshold: U256::from(12),
        };
        assert!(S::verify_aggregate(&shorter, MESSAGE, &aggregate).is_err());
    }

    fn signer_bits_are_those_aggregated<S: Keygen>() {
        let members = Members::<S>::new();

        for (signers, signed) in [
            (bits![0, 1, 1, 0], &[1, 2][..]),
            (bits![1, 1, 1, 1], &[0, 1, 2, 3]),
        ] {
            let aggregate =
                S::aggregate(&members.table(12), signers, members.sign(signed)).unwrap();
            assert_eq!(S::signer_bits(&aggregate), signers);
        }
    }

    fn commitment_bytes_cover_the_signers_and_signatures<S: Keygen>() {
        let members = Members::<S>::new();
        let aggregate =
            S::aggregate(&members.table(0), bits![0, 1, 1, 0], members.sign(&[1, 2])).unwrap();
        let bytes = S::commitment_bytes(&aggregate);
        assert_eq!(bytes, S::commitment_bytes(&aggregate.clone()));

        let other_signers =
            S::aggregate(&members.table(0), bits![1, 0, 1, 0], members.sign(&[1, 2])).unwrap();
        assert_ne!(S::commitment_bytes(&other_signers), bytes);

        let other_signatures =
            S::aggregate(&members.table(0), bits![0, 1, 1, 0], members.sign(&[1, 3])).unwrap();
        assert_ne!(S::commitment_bytes(&other_signatures), bytes);
    }

    /// Key generation is not part of [`Scheme`], so the tests bring their own.
    trait Keygen: Scheme {
        fn keypair() -> (Self::SecretKey, Self::PublicKey);
    }

    impl Keygen for Bls {
        fn keypair() -> (Self::SecretKey, Self::PublicKey) {
            let pair = KeyPair::generate(&mut rand::thread_rng());
            (pair.sign_key_ref().clone(), pair.ver_key())
        }
    }

    impl Keygen for SlhDsa<Sha2_128f> {
        fn keypair() -> (Self::SecretKey, Self::PublicKey) {
            let key = SecretKey::generate().unwrap();
            let public_key = key.public_key();
            (key, public_key)
        }
    }

    /// A stake table of four members, with their secret keys.
    struct Members<S: Scheme> {
        keys: Vec<S::SecretKey>,
        entries: Vec<S::StakeEntry>,
    }

    impl<S: Keygen> Members<S> {
        fn new() -> Self {
            let (keys, entries) = STAKES
                .iter()
                .map(|&stake| {
                    let (key, public_key) = S::keypair();
                    (key, S::stake_entry(public_key, U256::from(stake)))
                })
                .unzip();
            Self { keys, entries }
        }

        fn table(&self, threshold: u8) -> StakeTable<'_, S> {
            StakeTable {
                entries: &self.entries,
                threshold: U256::from(threshold),
            }
        }

        /// Signatures of `MESSAGE` by the members at `entries`, in that order.
        fn sign(&self, entries: &[usize]) -> Vec<S::Signature> {
            entries
                .iter()
                .map(|&entry| S::sign(&self.keys[entry], MESSAGE).unwrap())
                .collect()
        }
    }
}
