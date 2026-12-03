//! SLH-DSA (FIPS 205), the stateless hash-based signature scheme.
//!
//! Keys and signatures hold raw bytes, so they compare, hash and serialize without a
//! cryptographic library. Signing and verifying call OpenSSL and need the `openssl` feature.
//! Builds for constrained targets leave it off: there every signing and every verification fails
//! with [`Error::Unsupported`], and keys cannot be generated. [`SUPPORTED`] tells the two builds
//! apart at compile time.
//!
//! Signatures are the pure, hedged variant of FIPS 205. A signature is made under a [`Context`],
//! which is empty unless the caller names one.

use std::{
    collections::BTreeMap,
    fmt::{self, Debug, Display},
    marker::PhantomData,
};

use alloy_primitives::U256;
use ark_ff::{PrimeField, Zero};
use bitvec::prelude::*;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use sha2::{Digest, Sha256};
use tagged_base64::TaggedBase64;
use zeroize::{Zeroize, Zeroizing};

pub use self::{
    certificate::{Certificate, CertificateError, CertificateParams},
    params::{
        ParameterSet, Sha2_128f, Sha2_128s, Sha2_192f, Sha2_192s, Sha2_256f, Sha2_256s, Shake128f,
        Shake128s, Shake192f, Shake192s, Shake256f, Shake256s,
    },
};
use crate::{
    light_client::{CircuitField, ToFieldsLightClientCompat},
    stake_table::StakeTableEntry,
    traits::scheme::{Scheme, StakeTable},
};

mod certificate;
#[cfg(feature = "openssl")]
mod ossl;
mod params;

/// Whether this build signs and verifies: whether it has the `openssl` feature.
///
/// Without the feature every signature fails to verify. A caller that reduces verification to yes
/// or no cannot tell that from a forged signature, so a node built that way rejects every SLH-DSA
/// message and reports nothing else. The crate's own tests turn the feature on, and Cargo unifies
/// features across a workspace test build, so tests pass for a binary that forgot it. A binary
/// that verifies SLH-DSA therefore asserts this when it is compiled:
///
/// ```
/// const _: () = assert!(
///     hotshot_types::slh_dsa::SUPPORTED,
///     "enable the `openssl` feature of hotshot-types"
/// );
/// ```
pub const SUPPORTED: bool = cfg!(feature = "openssl");

/// The parameter set consensus signs with.
///
/// Provisional: the choice is open until the cost benchmark has run. It is an `f` set because a
/// node signs at least twice in a view of about 550 ms, and an `s` set takes 176 ms or more for
/// each signature. Changing it changes the length of every signature and the name in every tag,
/// and with them the bytes on the wire.
pub type ConsensusParameterSet = Sha2_128f;

/// SLH-DSA public key used to verify a consensus signature.
pub type SlhDsaPubKey = PublicKey<ConsensusParameterSet>;

/// SLH-DSA private key used to sign a consensus message.
pub type SlhDsaPrivKey = SecretKey<ConsensusParameterSet>;

/// SLH-DSA signature of a consensus message.
pub type SlhDsaSignature = Signature<ConsensusParameterSet>;

/// Certificate of SLH-DSA signatures of one consensus message.
pub type SlhDsaQc = Certificate<ConsensusParameterSet>;

/// SLH-DSA with the parameter set `P` as a [`Scheme`].
///
/// An aggregate is a [`Certificate`]: SLH-DSA signatures do not combine, so it lists them.
pub struct SlhDsa<P: ParameterSet>(PhantomData<P>);

/// An SLH-DSA public key: `PK.seed` and `PK.root`.
///
/// Any bytes of the right length are a public key. Nothing ties a key to a validator until a
/// stake table does.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PublicKey<P: ParameterSet>(P::PublicKeyBytes);

/// An SLH-DSA secret key: `SK.seed`, `SK.prf` and the public key.
///
/// The secret bytes are zeroed when the key is dropped.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct SecretKey<P: ParameterSet> {
    /// `SK.seed` and `SK.prf`.
    secret: Box<[u8]>,
    public: PublicKey<P>,
}

/// An SLH-DSA signature.
///
/// Signing is randomized, so one key gives many signatures of one message.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Signature<P: ParameterSet> {
    bytes: Box<[u8]>,
    set: PhantomData<P>,
}

/// A FIPS 205 context string: up to 255 bytes that a signature is bound to.
///
/// A signature verifies only under the context it was made under. A key that signs for several
/// purposes gives each one its own context, so that a signature made for one purpose is never
/// accepted for another, whatever the messages are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Context<'a>(&'a [u8]);

/// A context string is longer than FIPS 205 allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "an SLH-DSA context string is at most {} bytes, got {len}",
    Context::MAX_LEN
)]
pub struct ContextTooLong {
    pub len: usize,
}

/// Errors from parsing, signing and verifying.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("an SLH-DSA public key of this parameter set is {expected} bytes, got {actual}")]
    PublicKeyLength { expected: usize, actual: usize },
    #[error("an SLH-DSA secret key of this parameter set is {expected} bytes, got {actual}")]
    SecretKeyLength { expected: usize, actual: usize },
    #[error("an SLH-DSA signature of this parameter set is {expected} bytes, got {actual}")]
    SignatureLength { expected: usize, actual: usize },
    #[error(
        "an SLH-DSA key generation seed of this parameter set is {expected} bytes, got {actual}"
    )]
    SeedLength { expected: usize, actual: usize },
    #[error(transparent)]
    Context(#[from] ContextTooLong),
    #[error("expected the tag {expected}, got {actual}")]
    Tag {
        expected: &'static str,
        actual: String,
    },
    #[error("the public half of an SLH-DSA secret key is not the one its secret half derives")]
    PublicKeyMismatch,
    #[error("invalid SLH-DSA signature")]
    InvalidSignature,
    #[error("this build has no SLH-DSA implementation; it needs the `openssl` feature")]
    Unsupported,
    #[cfg(feature = "openssl")]
    #[error("OpenSSL failed: {0}")]
    OpenSsl(#[from] openssl::error::ErrorStack),
}

impl<'a> Context<'a> {
    /// The empty context, which [`SecretKey::sign`] and [`PublicKey::verify`] use.
    pub const EMPTY: Context<'static> = Context(&[]);
    /// The length of the longest context.
    pub const MAX_LEN: usize = 255;

    /// A context is a fixed label in practice, so this is `const` and a caller can build its
    /// context at compile time.
    pub const fn new(bytes: &'a [u8]) -> Result<Self, ContextTooLong> {
        if bytes.len() > Self::MAX_LEN {
            return Err(ContextTooLong { len: bytes.len() });
        }
        Ok(Self(bytes))
    }

    pub const fn as_bytes(&self) -> &'a [u8] {
        self.0
    }
}

impl<P: ParameterSet> PublicKey<P> {
    /// The tag of a public key in its [`TaggedBase64`] form.
    pub const TAG: &'static str = P::PUBLIC_KEY_TAG;

    /// Checks that `signature` signs `message` under this key and the empty context.
    ///
    /// A valid signature shows only that the holder of this key signed. The caller looks the key
    /// up in a stake table to learn whether that matters.
    pub fn verify(&self, message: &[u8], signature: &Signature<P>) -> Result<(), Error> {
        self.verify_with_context(Context::EMPTY, message, signature)
    }

    /// Checks that `signature` signs `message` under this key and `context`.
    pub fn verify_with_context(
        &self,
        context: Context<'_>,
        message: &[u8],
        signature: &Signature<P>,
    ) -> Result<(), Error> {
        #[cfg(feature = "openssl")]
        return ossl::verify(self, context, message, signature);

        #[cfg(not(feature = "openssl"))]
        {
            let _ = (context, message, signature);
            Err(Error::Unsupported)
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_ref()
    }
}

impl<P: ParameterSet> SecretKey<P> {
    /// The tag of a secret key in its [`TaggedBase64`] form.
    pub const TAG: &'static str = P::SECRET_KEY_TAG;

    /// A new random key.
    #[cfg(feature = "openssl")]
    pub fn generate() -> Result<Self, Error> {
        ossl::generate(None)
    }

    /// The key that `seed` determines: `SK.seed`, `SK.prf` and `PK.seed`, as in
    /// `slh_keygen_internal` of FIPS 205.
    ///
    /// The seed is as secret as the key.
    #[cfg(feature = "openssl")]
    pub fn from_seed(seed: &[u8]) -> Result<Self, Error> {
        if seed.len() != P::SEED_LEN {
            return Err(Error::SeedLength {
                expected: P::SEED_LEN,
                actual: seed.len(),
            });
        }
        ossl::generate(Some(seed))
    }

    /// Signs `message` under the empty context.
    ///
    /// Takes from milliseconds to hundreds of milliseconds, depending on the parameter set, so
    /// async callers run it on a blocking thread.
    pub fn sign(&self, message: &[u8]) -> Result<Signature<P>, Error> {
        self.sign_with_context(Context::EMPTY, message)
    }

    /// Signs `message` under `context`. Only a verifier that names the same context accepts the
    /// signature.
    pub fn sign_with_context(
        &self,
        context: Context<'_>,
        message: &[u8],
    ) -> Result<Signature<P>, Error> {
        #[cfg(feature = "openssl")]
        return ossl::sign(self, context, message);

        #[cfg(not(feature = "openssl"))]
        {
            let _ = (context, message);
            Err(Error::Unsupported)
        }
    }

    pub fn public_key(&self) -> PublicKey<P> {
        self.public
    }

    /// Splits the FIPS 205 encoding of a key, trusting that its public half is its own.
    fn from_bytes_unchecked(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() != P::SECRET_KEY_LEN {
            return Err(Error::SecretKeyLength {
                expected: P::SECRET_KEY_LEN,
                actual: bytes.len(),
            });
        }
        let (secret, public) = bytes.split_at(P::SECRET_KEY_LEN - P::PUBLIC_KEY_LEN);
        Ok(Self {
            secret: secret.into(),
            public: public.try_into()?,
        })
    }

    /// The key as FIPS 205 encodes it.
    pub fn to_bytes(&self) -> Zeroizing<Vec<u8>> {
        Zeroizing::new([&*self.secret, self.public.as_bytes()].concat())
    }

    pub fn to_tagged_base64(&self) -> TaggedBase64 {
        tagged(Self::TAG, &self.to_bytes())
    }
}

impl<P: ParameterSet> Signature<P> {
    /// The tag of a signature in its [`TaggedBase64`] form.
    pub const TAG: &'static str = P::SIGNATURE_TAG;

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

impl<P: ParameterSet> Scheme for SlhDsa<P> {
    type Aggregate = Certificate<P>;
    type AggregateError = CertificateError;
    type Error = Error;
    type PublicKey = PublicKey<P>;
    type SecretKey = SecretKey<P>;
    type Signature = Signature<P>;
    type StakeEntry = StakeTableEntry<PublicKey<P>>;

    fn sign(key: &SecretKey<P>, message: &[u8]) -> Result<Signature<P>, Error> {
        key.sign(message)
    }

    fn verify(key: &PublicKey<P>, message: &[u8], signature: &Signature<P>) -> Result<(), Error> {
        key.verify(message, signature)
    }

    fn stake_entry(key: PublicKey<P>, stake: U256) -> StakeTableEntry<PublicKey<P>> {
        StakeTableEntry {
            stake_key: key,
            stake_amount: stake,
        }
    }

    fn aggregate(
        table: &StakeTable<'_, Self>,
        signatures: BTreeMap<usize, Signature<P>>,
    ) -> Result<Certificate<P>, CertificateError> {
        Certificate::assemble(&certificate_params(table), &signatures)
    }

    fn verify_aggregate(
        table: &StakeTable<'_, Self>,
        message: &[u8],
        aggregate: &Certificate<P>,
    ) -> Result<U256, CertificateError> {
        aggregate.check(&certificate_params(table), message)
    }

    fn signer_bits(aggregate: &Certificate<P>) -> &BitSlice {
        aggregate.signers()
    }

    fn commitment_bytes(aggregate: &Certificate<P>) -> Vec<u8> {
        aggregate.commitment_bytes()
    }
}

fn certificate_params<'a, P: ParameterSet>(
    table: &StakeTable<'a, SlhDsa<P>>,
) -> CertificateParams<'a, P> {
    CertificateParams {
        entries: table.entries,
        threshold: table.threshold,
    }
}

impl<P: ParameterSet> ToFieldsLightClientCompat for PublicKey<P> {
    /// As many as a BLS key gives, so a stake table entry keeps its shape.
    const SIZE: usize = 3;

    /// A digest of the key, and two zeros.
    ///
    /// The digest is cut to 31 bytes, which fit the field without reduction.
    fn to_fields(&self) -> Vec<CircuitField> {
        let digest = Sha256::new()
            .chain_update(b"SLH-DSA light client key")
            .chain_update(self.as_bytes())
            .finalize();
        vec![
            CircuitField::from_le_bytes_mod_order(&digest[..31]),
            CircuitField::zero(),
            CircuitField::zero(),
        ]
    }
}

impl<P: ParameterSet> TryFrom<&[u8]> for PublicKey<P> {
    type Error = Error;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let key = bytes.try_into().map_err(|_| Error::PublicKeyLength {
            expected: P::PUBLIC_KEY_LEN,
            actual: bytes.len(),
        })?;
        Ok(Self(key))
    }
}

impl<P: ParameterSet> TryFrom<&[u8]> for SecretKey<P> {
    type Error = Error;

    /// Parses a key as FIPS 205 encodes it.
    ///
    /// The encoding repeats the public key, which the first three parts already determine. A key
    /// whose public half is another key's signs, but its signatures verify under neither, and
    /// [`SecretKey::public_key`] names a key the node cannot sign for. The public half is
    /// therefore derived again and compared, which costs one key generation.
    ///
    /// Without the `openssl` feature nothing can derive it, and the halves are not compared. Such
    /// a build cannot sign either.
    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let key = Self::from_bytes_unchecked(bytes)?;
        #[cfg(feature = "openssl")]
        if Self::from_seed(&bytes[..P::SEED_LEN])?.public != key.public {
            return Err(Error::PublicKeyMismatch);
        }
        Ok(key)
    }
}

impl<P: ParameterSet> TryFrom<Vec<u8>> for Signature<P> {
    type Error = Error;

    fn try_from(bytes: Vec<u8>) -> Result<Self, Self::Error> {
        if bytes.len() != P::SIGNATURE_LEN {
            return Err(Error::SignatureLength {
                expected: P::SIGNATURE_LEN,
                actual: bytes.len(),
            });
        }
        Ok(Self {
            bytes: bytes.into(),
            set: PhantomData,
        })
    }
}

impl<P: ParameterSet> TryFrom<&[u8]> for Signature<P> {
    type Error = Error;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        bytes.to_vec().try_into()
    }
}

impl<P: ParameterSet> TryFrom<&TaggedBase64> for SecretKey<P> {
    type Error = Error;

    fn try_from(value: &TaggedBase64) -> Result<Self, Self::Error> {
        untagged(Self::TAG, value)?.try_into()
    }
}

/// Gives a public type its [`TaggedBase64`] form, and serde through it: a string in
/// human-readable formats, and the tag with the bytes in binary ones. BLS keys and signatures
/// are serialized the same way, so a reader can tell the two schemes apart by the tag.
macro_rules! tagged_base64 {
    ($ty:ident) => {
        impl<P: ParameterSet> From<&$ty<P>> for TaggedBase64 {
            fn from(value: &$ty<P>) -> Self {
                tagged($ty::<P>::TAG, value.as_bytes())
            }
        }

        impl<P: ParameterSet> From<$ty<P>> for TaggedBase64 {
            fn from(value: $ty<P>) -> Self {
                (&value).into()
            }
        }

        impl<P: ParameterSet> TryFrom<&TaggedBase64> for $ty<P> {
            type Error = Error;

            fn try_from(value: &TaggedBase64) -> Result<Self, Self::Error> {
                untagged(Self::TAG, value)?.try_into()
            }
        }

        impl<P: ParameterSet> Serialize for $ty<P> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                TaggedBase64::from(self).serialize(serializer)
            }
        }

        impl<'de, P: ParameterSet> Deserialize<'de> for $ty<P> {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = TaggedBase64::deserialize(deserializer)?;
                Self::try_from(&value).map_err(D::Error::custom)
            }
        }
    };
}

tagged_base64!(PublicKey);
tagged_base64!(Signature);

impl<P: ParameterSet> Display for PublicKey<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", TaggedBase64::from(self))
    }
}

impl<P: ParameterSet> Debug for PublicKey<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

impl<P: ParameterSet> Debug for SecretKey<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretKey")
            .field("public", &self.public)
            .finish_non_exhaustive()
    }
}

impl<P: ParameterSet> Debug for Signature<P> {
    /// A signature is thousands of bytes, so only its start is shown.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}~", Self::TAG)?;
        for byte in self.bytes.iter().take(8) {
            write!(f, "{byte:02x}")?;
        }
        write!(f, "..({} bytes)", self.bytes.len())
    }
}

impl<P: ParameterSet> Drop for SecretKey<P> {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

fn tagged(tag: &'static str, bytes: &[u8]) -> TaggedBase64 {
    TaggedBase64::new(tag, bytes).expect("the tags of this module are valid base64 tags")
}

fn untagged<'a>(tag: &'static str, value: &'a TaggedBase64) -> Result<&'a [u8], Error> {
    if value.tag() != tag {
        return Err(Error::Tag {
            expected: tag,
            actual: value.tag(),
        });
    }
    Ok(value.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MESSAGE: &[u8] = b"slh-dsa test message";

    /// Runs the generic test `$test` once for each parameter set.
    macro_rules! for_each_parameter_set {
        ($($test:ident),* $(,)?) => {$(
            mod $test {
                use super::*;

                for_each_parameter_set!(@sets $test:
                    sha2_128s Sha2_128s, sha2_128f Sha2_128f, sha2_192s Sha2_192s,
                    sha2_192f Sha2_192f, sha2_256s Sha2_256s, sha2_256f Sha2_256f,
                    shake_128s Shake128s, shake_128f Shake128f, shake_192s Shake192s,
                    shake_192f Shake192f, shake_256s Shake256s, shake_256f Shake256f,
                );
            }
        )*};
        (@sets $test:ident: $($name:ident $set:ty,)*) => {$(
            #[test]
            fn $name() {
                super::$test::<$set>();
            }
        )*};
    }

    for_each_parameter_set!(
        signature_verifies_under_its_key,
        signature_verifies_only_under_its_context,
        signing_is_randomized,
        verify_rejects_other_key_message_or_signature,
        seed_determines_the_key,
        bytes_round_trip,
        secret_key_with_another_public_half_is_rejected,
        wrong_lengths_are_rejected,
        serde_round_trips_under_tags,
        light_client_fields_are_a_key_digest_and_two_zeros,
    );

    fn signature_verifies_under_its_key<P: ParameterSet>() {
        let key = SecretKey::<P>::generate().unwrap();
        let signature = key.sign(MESSAGE).unwrap();

        assert_eq!(key.public_key().as_bytes().len(), P::PUBLIC_KEY_LEN);
        assert_eq!(key.to_bytes().len(), P::SECRET_KEY_LEN);
        assert_eq!(signature.as_bytes().len(), P::SIGNATURE_LEN);
        key.public_key().verify(MESSAGE, &signature).unwrap();
    }

    fn signature_verifies_only_under_its_context<P: ParameterSet>() {
        const VOTE: Context = match Context::new(b"vote") {
            Ok(context) => context,
            Err(_) => panic!("the context is short"),
        };
        let other = Context::new(b"proof of possession").unwrap();
        let key = seeded::<P>(1);
        let public_key = key.public_key();

        let signature = key.sign_with_context(VOTE, MESSAGE).unwrap();
        public_key
            .verify_with_context(VOTE, MESSAGE, &signature)
            .unwrap();
        assert_invalid(public_key.verify_with_context(other, MESSAGE, &signature));
        assert_invalid(public_key.verify(MESSAGE, &signature));

        // `sign` and `verify` name the empty context.
        let plain = key.sign(MESSAGE).unwrap();
        public_key
            .verify_with_context(Context::EMPTY, MESSAGE, &plain)
            .unwrap();
        assert_invalid(public_key.verify_with_context(VOTE, MESSAGE, &plain));
    }

    #[test]
    fn a_context_is_at_most_255_bytes() {
        assert_eq!(Context::new(&[7; 255]).unwrap().as_bytes(), [7; 255]);
        assert_eq!(Context::new(&[]), Ok(Context::EMPTY));
        assert_eq!(Context::new(&[7; 256]), Err(ContextTooLong { len: 256 }));

        // The longest context signs and verifies.
        let longest = Context::new(&[7; 255]).unwrap();
        let key = seeded::<Sha2_128f>(1);
        let signature = key.sign_with_context(longest, MESSAGE).unwrap();
        key.public_key()
            .verify_with_context(longest, MESSAGE, &signature)
            .unwrap();
    }

    fn signing_is_randomized<P: ParameterSet>() {
        let key = seeded::<P>(1);
        let first = key.sign(MESSAGE).unwrap();
        let second = key.sign(MESSAGE).unwrap();

        assert_ne!(first, second);
        key.public_key().verify(MESSAGE, &first).unwrap();
        key.public_key().verify(MESSAGE, &second).unwrap();
    }

    fn verify_rejects_other_key_message_or_signature<P: ParameterSet>() {
        let key = seeded::<P>(1);
        let public_key = key.public_key();
        let signature = key.sign(MESSAGE).unwrap();
        public_key.verify(MESSAGE, &signature).unwrap();

        assert_invalid(seeded::<P>(2).public_key().verify(MESSAGE, &signature));
        assert_invalid(public_key.verify(b"other message", &signature));
        assert_invalid(public_key.verify(b"", &signature));
        for index in [0, P::SIGNATURE_LEN / 2, P::SIGNATURE_LEN - 1] {
            let mut bytes = signature.as_bytes().to_vec();
            bytes[index] ^= 0x01;
            let tampered = Signature::<P>::try_from(bytes).unwrap();
            assert_invalid(public_key.verify(MESSAGE, &tampered));
        }
    }

    fn seed_determines_the_key<P: ParameterSet>() {
        let seed = seed::<P>(1);
        let key = SecretKey::<P>::from_seed(&seed).unwrap();

        assert_eq!(key, SecretKey::<P>::from_seed(&seed).unwrap());
        assert_ne!(key, seeded::<P>(2));
        assert_ne!(key.public_key(), seeded::<P>(2).public_key());
        // FIPS 205 lays a secret key out as SK.seed, SK.prf, PK.seed and PK.root, and the seed
        // is the first three.
        assert_eq!(&key.to_bytes()[..P::SEED_LEN], seed.as_slice());
        assert_eq!(&key.to_bytes()[2 * P::N..], key.public_key().as_bytes());

        for len in [0, P::SEED_LEN - 1, P::SEED_LEN + 1] {
            let result = SecretKey::<P>::from_seed(&vec![7; len]);
            assert!(
                matches!(result, Err(Error::SeedLength { expected, actual })
                    if expected == P::SEED_LEN && actual == len),
                "length {len}: {result:?}"
            );
        }
    }

    fn bytes_round_trip<P: ParameterSet>() {
        let key = seeded::<P>(1);
        let signature = key.sign(MESSAGE).unwrap();

        let parsed_key = SecretKey::<P>::try_from(key.to_bytes().as_slice()).unwrap();
        assert_eq!(parsed_key, key);
        // The parsed key is the same key, not only the same bytes.
        key.public_key()
            .verify(MESSAGE, &parsed_key.sign(MESSAGE).unwrap())
            .unwrap();

        let public_key = PublicKey::<P>::try_from(key.public_key().as_bytes()).unwrap();
        assert_eq!(public_key, key.public_key());
        let parsed_signature = Signature::<P>::try_from(signature.as_bytes()).unwrap();
        assert_eq!(parsed_signature, signature);
        public_key.verify(MESSAGE, &parsed_signature).unwrap();
    }

    /// A secret key encodes `SK.seed`, `SK.prf`, `PK.seed` and `PK.root`. The root follows from
    /// the other three, so a key with any other root is not a key.
    fn secret_key_with_another_public_half_is_rejected<P: ParameterSet>() {
        let key = seeded::<P>(1);
        let other = seeded::<P>(2);

        let mut another_root = key.to_bytes().to_vec();
        another_root[3 * P::N..].copy_from_slice(&other.to_bytes()[3 * P::N..]);
        let mut another_public_key = key.to_bytes().to_vec();
        another_public_key[2 * P::N..].copy_from_slice(other.public_key().as_bytes());
        let mut another_secret = other.to_bytes().to_vec();
        another_secret[2 * P::N..].copy_from_slice(key.public_key().as_bytes());

        for bytes in [another_root, another_public_key, another_secret] {
            let result = SecretKey::<P>::try_from(bytes.as_slice());
            assert!(
                matches!(result, Err(Error::PublicKeyMismatch)),
                "{result:?}"
            );
            let tagged = TaggedBase64::new(P::SECRET_KEY_TAG, &bytes).unwrap();
            assert!(SecretKey::<P>::try_from(&tagged).is_err());
        }
    }

    fn wrong_lengths_are_rejected<P: ParameterSet>() {
        for len in [0, P::PUBLIC_KEY_LEN - 1, P::PUBLIC_KEY_LEN + 1] {
            let result = PublicKey::<P>::try_from(vec![7; len].as_slice());
            assert!(
                matches!(result, Err(Error::PublicKeyLength { expected, actual })
                    if expected == P::PUBLIC_KEY_LEN && actual == len),
                "length {len}: {result:?}"
            );
        }
        for len in [0, P::SECRET_KEY_LEN - 1, P::SECRET_KEY_LEN + 1] {
            let result = SecretKey::<P>::try_from(vec![7; len].as_slice());
            assert!(
                matches!(result, Err(Error::SecretKeyLength { expected, actual })
                    if expected == P::SECRET_KEY_LEN && actual == len),
                "length {len}: {result:?}"
            );
        }
        for len in [0, P::SIGNATURE_LEN - 1, P::SIGNATURE_LEN + 1] {
            let result = Signature::<P>::try_from(vec![7; len]);
            assert!(
                matches!(result, Err(Error::SignatureLength { expected, actual })
                    if expected == P::SIGNATURE_LEN && actual == len),
                "length {len}: {result:?}"
            );
        }
    }

    fn serde_round_trips_under_tags<P: ParameterSet>() {
        let key = seeded::<P>(1);
        let public_key = key.public_key();
        let signature = key.sign(MESSAGE).unwrap();

        let json = serde_json::to_string(&public_key).unwrap();
        assert!(
            json.starts_with(&format!("\"{}~", P::PUBLIC_KEY_TAG)),
            "{json}"
        );
        assert_eq!(json, format!("\"{public_key}\""));
        assert_eq!(
            serde_json::from_str::<PublicKey<P>>(&json).unwrap(),
            public_key
        );
        let bytes = bincode::serialize(&public_key).unwrap();
        assert_eq!(
            bincode::deserialize::<PublicKey<P>>(&bytes).unwrap(),
            public_key
        );

        let json = serde_json::to_string(&signature).unwrap();
        assert!(
            json.starts_with(&format!("\"{}~", P::SIGNATURE_TAG)),
            "{json}"
        );
        assert_eq!(
            serde_json::from_str::<Signature<P>>(&json).unwrap(),
            signature
        );
        let bytes = bincode::serialize(&signature).unwrap();
        assert_eq!(
            bincode::deserialize::<Signature<P>>(&bytes).unwrap(),
            signature
        );

        let tagged = key.to_tagged_base64();
        assert_eq!(tagged.tag(), P::SECRET_KEY_TAG);
        assert_eq!(SecretKey::<P>::try_from(&tagged).unwrap(), key);

        // A value under another tag is rejected, in both formats.
        let other = serde_json::to_string(&TaggedBase64::new("BLS_VER_KEY", &[7; 64]).unwrap());
        assert!(serde_json::from_str::<PublicKey<P>>(&other.unwrap()).is_err());
        assert!(bincode::deserialize::<PublicKey<P>>(&bytes).is_err());
        assert!(matches!(
            PublicKey::<P>::try_from(&TaggedBase64::from(&signature)),
            Err(Error::Tag { expected, actual })
                if expected == P::PUBLIC_KEY_TAG && actual == P::SIGNATURE_TAG
        ));
    }

    fn light_client_fields_are_a_key_digest_and_two_zeros<P: ParameterSet>() {
        let key = PublicKey::<P>::try_from(vec![7; P::PUBLIC_KEY_LEN].as_slice()).unwrap();
        let other = PublicKey::<P>::try_from(vec![8; P::PUBLIC_KEY_LEN].as_slice()).unwrap();
        let preimage = [b"SLH-DSA light client key", key.as_bytes()].concat();
        let digest = Sha256::digest(preimage);

        let fields = key.to_fields();
        assert_eq!(fields.len(), 3);
        assert_eq!(fields.len(), PublicKey::<P>::SIZE);
        assert_eq!(
            fields[0],
            CircuitField::from_le_bytes_mod_order(&digest[..31])
        );
        assert_eq!(fields[1..], [CircuitField::zero(); 2]);
        assert_ne!(fields[0], other.to_fields()[0]);
    }

    /// The fields of a stake table entry feed the light client's stake table commitment, so the
    /// first is pinned for a fixed key. The number is the first 31 bytes, read little-endian, of
    /// what `sha256sum` gives for the label followed by the key.
    #[test]
    fn light_client_fields_are_pinned() {
        let key = SlhDsaPubKey::try_from([7; 32].as_slice()).unwrap();

        assert_eq!(
            key.to_fields()[0].to_string(),
            "210078032503972291749094816107336942601597726403309966920291009030371228040"
        );
    }

    /// SHA2-128s and SHAKE-128s keys and signatures have the same lengths, as do the other
    /// pairs, so a value of one set parses as the other's bytes. The tag is what rejects it.
    #[test]
    fn a_tag_names_its_parameter_set() {
        assert_eq!(Sha2_128s::PUBLIC_KEY_TAG, "SLH_DSA_SHA2_128S_VER_KEY");
        assert_eq!(Sha2_128s::SECRET_KEY_TAG, "SLH_DSA_SHA2_128S_SIGNING_KEY");
        assert_eq!(Sha2_128s::SIGNATURE_TAG, "SLH_DSA_SHA2_128S_SIG");
        assert_eq!(Shake256f::SIGNATURE_TAG, "SLH_DSA_SHAKE_256F_SIG");

        let key = seeded::<Sha2_128s>(1);
        let signature = key.sign(MESSAGE).unwrap();
        assert_eq!(Sha2_128s::SIGNATURE_LEN, Shake128s::SIGNATURE_LEN);

        let public_key = serde_json::to_string(&key.public_key()).unwrap();
        assert!(serde_json::from_str::<PublicKey<Shake128s>>(&public_key).is_err());
        assert!(serde_json::from_str::<PublicKey<Sha2_128f>>(&public_key).is_err());
        let json = serde_json::to_string(&signature).unwrap();
        assert!(serde_json::from_str::<Signature<Shake128s>>(&json).is_err());
        let bytes = bincode::serialize(&signature).unwrap();
        assert!(bincode::deserialize::<Signature<Shake128s>>(&bytes).is_err());
        assert!(SecretKey::<Shake128s>::try_from(&key.to_tagged_base64()).is_err());
    }

    /// `Debug` must not print a secret key, and must not print a whole signature.
    #[test]
    fn debug_hides_secrets_and_shortens_signatures() {
        let key = seeded::<ConsensusParameterSet>(1);
        let signature = key.sign(MESSAGE).unwrap();

        assert_eq!(
            format!("{key:?}"),
            format!("SecretKey {{ public: {}, .. }}", key.public_key())
        );
        assert!(format!("{signature:?}").len() < 100);
    }

    /// OpenSSL and the `fips205` crate derive the same key from a seed, and each verifies the
    /// other's signatures, under the empty context and under a named one. This pins the key
    /// layout, the seed order, the context string and the pure (not pre-hashed) variant against
    /// an independent implementation.
    macro_rules! agrees_with_fips205 {
        ($($name:ident: $set:ty, $reference:ident, n = $n:literal;)*) => {$(
            #[test]
            fn $name() {
                use fips205::{
                    $reference as reference,
                    traits::{KeyGen, SerDes, Signer, Verifier},
                };

                let seed = seed::<$set>(1);
                let key = SecretKey::<$set>::from_seed(&seed).unwrap();
                let part = |i: usize| <[u8; $n]>::try_from(&seed[i * $n..(i + 1) * $n]).unwrap();
                let (their_public_key, their_key) =
                    reference::KG::keygen_from_seed(&part(0), &part(1), &part(2));

                let ours = key.sign(MESSAGE).unwrap();
                assert!(their_public_key.verify(MESSAGE, ours.as_bytes().try_into().unwrap(), b""));
                let theirs = their_key.try_sign(MESSAGE, b"", true).unwrap();
                let theirs = Signature::<$set>::try_from(theirs.as_slice()).unwrap();
                key.public_key().verify(MESSAGE, &theirs).unwrap();

                let context = Context::new(b"a context").unwrap();
                let ours = key.sign_with_context(context, MESSAGE).unwrap();
                let ours: &[u8; <$set>::SIGNATURE_LEN] = ours.as_bytes().try_into().unwrap();
                assert!(their_public_key.verify(MESSAGE, ours, context.as_bytes()));
                assert!(!their_public_key.verify(MESSAGE, ours, b""));
                let theirs = their_key.try_sign(MESSAGE, context.as_bytes(), true).unwrap();
                let theirs = Signature::<$set>::try_from(theirs.as_slice()).unwrap();
                key.public_key().verify_with_context(context, MESSAGE, &theirs).unwrap();

                assert_eq!(key.public_key().as_bytes(), their_public_key.into_bytes());
                assert_eq!(key.to_bytes().as_slice(), their_key.into_bytes());
            }
        )*};
    }

    agrees_with_fips205! {
        agrees_with_fips205_sha2_128s: Sha2_128s, slh_dsa_sha2_128s, n = 16;
        agrees_with_fips205_sha2_128f: Sha2_128f, slh_dsa_sha2_128f, n = 16;
        agrees_with_fips205_sha2_192f: Sha2_192f, slh_dsa_sha2_192f, n = 24;
        agrees_with_fips205_sha2_256f: Sha2_256f, slh_dsa_sha2_256f, n = 32;
        agrees_with_fips205_shake_128f: Shake128f, slh_dsa_shake_128f, n = 16;
        agrees_with_fips205_shake_256f: Shake256f, slh_dsa_shake_256f, n = 32;
    }

    /// The consensus key and signature lengths. A change here changes bytes on the wire.
    #[test]
    fn consensus_parameter_set_lengths() {
        assert_eq!(
            ConsensusParameterSet::NAME.to_str(),
            Ok("SLH-DSA-SHA2-128f")
        );
        assert_eq!(ConsensusParameterSet::PUBLIC_KEY_LEN, 32);
        assert_eq!(ConsensusParameterSet::SIGNATURE_LEN, 17088);
    }

    fn seed<P: ParameterSet>(fill: u8) -> Vec<u8> {
        (0..P::SEED_LEN)
            .map(|i| fill.wrapping_add(i as u8))
            .collect()
    }

    fn seeded<P: ParameterSet>(fill: u8) -> SecretKey<P> {
        SecretKey::from_seed(&seed::<P>(fill)).unwrap()
    }

    fn assert_invalid(result: Result<(), Error>) {
        assert!(matches!(result, Err(Error::InvalidSignature)), "{result:?}");
    }
}
