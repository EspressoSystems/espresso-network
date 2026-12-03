//! A signature scheme with certificates, apart from the use consensus makes of it.

use std::{
    collections::BTreeMap,
    fmt::{Debug, Display},
    hash::Hash,
};

use alloy_primitives::U256;
use bitvec::prelude::*;

use crate::stake_table::StakeTableEntry;

/// A signature scheme whose signatures of one message combine into an aggregate.
///
/// A scheme knows keys, signatures and stake. It knows no epoch, protocol version or node: the
/// caller picks the scheme and the stake table.
pub trait Scheme: Sized {
    type PublicKey: Clone + Debug + Display + Eq + Hash + Send + Sync;
    type SecretKey: Clone + Debug + Eq + Hash + Send + Sync;
    type Signature: Clone + Debug + Eq + Hash + Send + Sync;

    /// The signatures of several stake table entries over one message, with one bit for each
    /// entry that says whether it signed.
    type Aggregate: Clone + Debug + Eq + Hash + Send + Sync;

    /// Why a signature could not be made or does not verify.
    type Error: std::error::Error + Send + Sync + 'static;

    /// Why an aggregate could not be built or does not verify.
    type AggregateError: std::error::Error + Send + Sync + 'static;

    /// The public key that verifies what `key` signs.
    fn public_key(key: &Self::SecretKey) -> Self::PublicKey;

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

    /// Combines `signatures`, each under its signer's index in `table`.
    ///
    /// A scheme that does not aggregate lists its signatures in index order, and a verifier
    /// pairs each one with the key at its index. Taking them by index leaves no order for a
    /// caller to get wrong. The map is borrowed, as `SignatureKey::assemble` borrows it. The
    /// signatures themselves are not checked.
    ///
    /// # Errors
    /// Fails if an index is outside `table`, or if the signers hold less than the threshold.
    fn aggregate(
        table: &StakeTable<'_, Self>,
        signatures: &BTreeMap<usize, Self::Signature>,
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
///
/// It holds the scheme's own keys. A stake table of consensus holds keys of either scheme, so
/// its caller takes the keys of one scheme out of it first.
pub struct StakeTable<'a, S: Scheme> {
    /// The entries, in the order of an aggregate's signer bits.
    pub entries: &'a [StakeTableEntry<S::PublicKey>],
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
        public_key_is_that_of_the_secret_key,
        signature_verifies_under_its_key,
        verify_rejects_another_key_or_message,
        aggregate_does_not_depend_on_insertion_order,
        verify_aggregate_rejects_another_message,
        verify_aggregate_rejects_a_signature_by_another_key,
        stake_below_the_threshold_is_rejected,
        aggregate_rejects_an_index_outside_the_stake_table,
        verify_aggregate_rejects_a_shorter_stake_table,
        verify_aggregate_rejects_a_longer_stake_table,
        signer_bits_are_those_aggregated,
        commitment_bytes_cover_the_signers_and_signatures,
    );

    fn public_key_is_that_of_the_secret_key<S: Keygen>() {
        let key = S::secret_key();
        let other = S::secret_key();

        assert_eq!(S::public_key(&key), S::public_key(&key.clone()));
        assert_ne!(S::public_key(&key), S::public_key(&other));
    }

    fn signature_verifies_under_its_key<S: Keygen>() {
        let key = S::secret_key();
        let signature = S::sign(&key, MESSAGE).unwrap();

        S::verify(&S::public_key(&key), MESSAGE, &signature).unwrap();
    }

    fn verify_rejects_another_key_or_message<S: Keygen>() {
        let key = S::secret_key();
        let public_key = S::public_key(&key);
        let other_key = S::public_key(&S::secret_key());
        let signature = S::sign(&key, MESSAGE).unwrap();
        S::verify(&public_key, MESSAGE, &signature).unwrap();

        assert!(S::verify(&other_key, MESSAGE, &signature).is_err());
        assert!(S::verify(&public_key, OTHER_MESSAGE, &signature).is_err());
    }

    /// Votes arrive in any order, and every scheme gives one aggregate for them. A BLS aggregate
    /// is a sum, which has no order. An SLH-DSA aggregate lists its signatures, and the index
    /// each one is under fixes their order.
    fn aggregate_does_not_depend_on_insertion_order<S: Keygen>() {
        let members = Members::<S>::new();
        let ascending = members.sign(&[1, 2, 3]);
        let mut descending = BTreeMap::new();
        for index in [3, 2, 1] {
            descending.insert(index, ascending[&index].clone());
        }

        let aggregate = S::aggregate(&members.table(14), &descending).unwrap();

        assert_eq!(
            aggregate,
            S::aggregate(&members.table(14), &ascending).unwrap()
        );
        let stake = S::verify_aggregate(&members.table(14), MESSAGE, &aggregate).unwrap();
        assert_eq!(stake, U256::from(14));
    }

    fn verify_aggregate_rejects_another_message<S: Keygen>() {
        let members = Members::<S>::new();
        let aggregate = S::aggregate(&members.table(12), &members.sign(&[1, 2])).unwrap();

        assert!(S::verify_aggregate(&members.table(12), OTHER_MESSAGE, &aggregate).is_err());
    }

    /// A signature by a key outside the stake table does not count for the entry it stands for.
    fn verify_aggregate_rejects_a_signature_by_another_key<S: Keygen>() {
        let members = Members::<S>::new();
        let outsider = S::secret_key();
        let mut signatures = members.sign(&[1, 2]);
        signatures.insert(2, S::sign(&outsider, MESSAGE).unwrap());
        let aggregate = S::aggregate(&members.table(12), &signatures).unwrap();

        assert!(S::verify_aggregate(&members.table(12), MESSAGE, &aggregate).is_err());
    }

    fn stake_below_the_threshold_is_rejected<S: Keygen>() {
        let members = Members::<S>::new();

        let built = S::aggregate(&members.table(13), &members.sign(&[1, 2]));
        assert!(built.is_err());

        // An aggregate that met one threshold is verified against a higher one.
        let aggregate = S::aggregate(&members.table(12), &members.sign(&[1, 2])).unwrap();
        S::verify_aggregate(&members.table(12), MESSAGE, &aggregate).unwrap();
        assert!(S::verify_aggregate(&members.table(13), MESSAGE, &aggregate).is_err());
    }

    fn aggregate_rejects_an_index_outside_the_stake_table<S: Keygen>() {
        let members = Members::<S>::new();
        // The last index of the table is inside it.
        S::aggregate(&members.table(0), &members.sign(&[1, 3])).unwrap();

        for outside in [4, 5, usize::MAX] {
            let mut signatures = members.sign(&[1, 3]);
            let signature = signatures.remove(&3).unwrap();
            signatures.insert(outside, signature);

            let built = S::aggregate(&members.table(0), &signatures);
            assert!(built.is_err(), "index {outside}");
        }
    }

    /// An aggregate of one stake table is verified against a shorter one.
    fn verify_aggregate_rejects_a_shorter_stake_table<S: Keygen>() {
        let members = Members::<S>::new();
        let aggregate = S::aggregate(&members.table(12), &members.sign(&[1, 2])).unwrap();
        let shorter = StakeTable::<S> {
            entries: &members.entries[..3],
            threshold: U256::from(12),
        };
        assert!(S::verify_aggregate(&shorter, MESSAGE, &aggregate).is_err());
    }

    /// An aggregate with fewer signer bits than the stake table has entries. Its signers hold
    /// the threshold in both tables, so the length is what is rejected.
    fn verify_aggregate_rejects_a_longer_stake_table<S: Keygen>() {
        let members = Members::<S>::new();
        let shorter = StakeTable::<S> {
            entries: &members.entries[..3],
            threshold: U256::from(12),
        };
        let aggregate = S::aggregate(&shorter, &members.sign(&[1, 2])).unwrap();
        S::verify_aggregate(&shorter, MESSAGE, &aggregate).unwrap();

        assert!(S::verify_aggregate(&members.table(12), MESSAGE, &aggregate).is_err());
    }

    fn signer_bits_are_those_aggregated<S: Keygen>() {
        let members = Members::<S>::new();

        for (signers, signed) in [
            (bits![0, 1, 1, 0], &[1, 2][..]),
            (bits![1, 1, 1, 1], &[0, 1, 2, 3]),
        ] {
            let aggregate = S::aggregate(&members.table(12), &members.sign(signed)).unwrap();
            assert_eq!(S::signer_bits(&aggregate), signers);
        }
    }

    fn commitment_bytes_cover_the_signers_and_signatures<S: Keygen>() {
        let members = Members::<S>::new();
        let signatures = members.sign(&[1, 2]);
        let aggregate = S::aggregate(&members.table(0), &signatures).unwrap();
        let bytes = S::commitment_bytes(&aggregate);
        assert_eq!(bytes, S::commitment_bytes(&aggregate.clone()));

        // The same signatures under other indices.
        let moved = [0, 2].into_iter().zip(signatures.into_values()).collect();
        let other_signers = S::aggregate(&members.table(0), &moved).unwrap();
        assert_ne!(S::commitment_bytes(&other_signers), bytes);

        // Other signatures under the same indices.
        let replaced = [1, 2].into_iter().zip(members.sign(&[1, 3]).into_values());
        let other_signatures = S::aggregate(&members.table(0), &replaced.collect()).unwrap();
        assert_ne!(S::commitment_bytes(&other_signatures), bytes);
    }

    /// Key generation is not part of [`Scheme`], so the tests bring their own.
    trait Keygen: Scheme {
        fn secret_key() -> Self::SecretKey;
    }

    impl Keygen for Bls {
        fn secret_key() -> Self::SecretKey {
            KeyPair::generate(&mut rand::thread_rng())
                .sign_key_ref()
                .clone()
        }
    }

    impl Keygen for SlhDsa<Sha2_128f> {
        fn secret_key() -> Self::SecretKey {
            SecretKey::generate().unwrap()
        }
    }

    /// A stake table of four members, with their secret keys.
    struct Members<S: Scheme> {
        keys: Vec<S::SecretKey>,
        entries: Vec<StakeTableEntry<S::PublicKey>>,
    }

    impl<S: Keygen> Members<S> {
        fn new() -> Self {
            let (keys, entries) = STAKES
                .iter()
                .map(|&stake| {
                    let key = S::secret_key();
                    let entry = StakeTableEntry {
                        stake_key: S::public_key(&key),
                        stake_amount: U256::from(stake),
                    };
                    (key, entry)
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

        /// Signatures of `MESSAGE` by the members at `entries`, each under its member's index.
        fn sign(&self, entries: &[usize]) -> BTreeMap<usize, S::Signature> {
            entries
                .iter()
                .map(|&entry| (entry, S::sign(&self.keys[entry], MESSAGE).unwrap()))
                .collect()
        }
    }
}
