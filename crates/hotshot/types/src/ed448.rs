//! Ed448 (RFC 8032), the Edwards-curve signature scheme over Curve448.
//!
//! Keys and signatures hold raw bytes, so they compare, hash and serialize without a
//! cryptographic library. Key generation, signing and deriving a public key call OpenSSL and need
//! the `openssl` feature. Without it those fail with [`Error::Unsupported`], and keys cannot be
//! generated. Verification calls OpenSSL with the feature, and without it the `crrl` crate, which
//! is plain Rust: a build for a constrained target, such as a zkVM guest, verifies but cannot
//! sign. [`crate::slh_dsa::SUPPORTED`] tells the two builds apart at compile time, for both
//! schemes.
//!
//! Signatures are the pure variant of RFC 8032, not Ed448ph, under the empty context string.
//! Signing is deterministic: a key gives one signature of a message.

use std::{
    fmt::{self, Debug, Display},
    hash::{Hash, Hasher},
};

use tagged_base64::TaggedBase64;
use zeroize::{Zeroize, Zeroizing};

use crate::tagged_bytes::{TagMismatch, tagged, untagged};

#[cfg(feature = "openssl")]
mod ossl;
mod pure;
#[cfg(test)]
mod tests;

/// An Ed448 public key: a point of the curve, encoded as RFC 8032 encodes it.
///
/// Any 57 bytes are a public key here. One that encodes no point verifies no signature.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Ed448PubKey([u8; Ed448PubKey::LEN]);

/// An Ed448 secret key: the 57 random bytes that RFC 8032 calls the private key, and the public
/// key they derive.
///
/// The secret bytes are boxed, so moving a key leaves no copy of them behind, and zeroed when the
/// key is dropped. Keys compare and hash by their public keys, which their secrets determine, so
/// comparing or hashing never reads the secret.
#[derive(Clone)]
pub struct Ed448PrivKey {
    secret: Box<[u8; Ed448PrivKey::LEN]>,
    public: Ed448PubKey,
}

/// An Ed448 signature: the encoded point `R`, then the scalar `S`.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Ed448Signature([u8; Ed448Signature::LEN]);

/// Errors from parsing, signing and verifying.
///
/// Non-exhaustive because the `OpenSsl` variant exists only with the `openssl` feature, as in
/// [`crate::slh_dsa::Error`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("an Ed448 public key is {expected} bytes, got {actual}")]
    PublicKeyLength { expected: usize, actual: usize },
    #[error("an Ed448 secret key is {expected} bytes, got {actual}")]
    SecretKeyLength { expected: usize, actual: usize },
    #[error("an Ed448 signature is {expected} bytes, got {actual}")]
    SignatureLength { expected: usize, actual: usize },
    #[error("expected the tag {expected}, got {actual}")]
    Tag {
        expected: &'static str,
        actual: String,
    },
    #[error("invalid Ed448 signature")]
    InvalidSignature,
    #[error(
        "this build cannot sign with Ed448 or derive a public key; it needs the `openssl` feature"
    )]
    Unsupported,
    #[cfg(feature = "openssl")]
    #[error("OpenSSL failed: {0}")]
    OpenSsl(#[from] openssl::error::ErrorStack),
}

impl From<TagMismatch> for Error {
    fn from(TagMismatch { expected, actual }: TagMismatch) -> Self {
        Self::Tag { expected, actual }
    }
}

impl Ed448PubKey {
    pub const LEN: usize = 57;

    /// The tag of a public key in its [`TaggedBase64`] form.
    pub const TAG: &'static str = "ED448_VER_KEY";

    /// Checks that `signature` signs `message` under this key.
    ///
    /// A key that encodes no point, or a point of small order, fails as a signature that does
    /// not verify does, with [`Error::InvalidSignature`]: both come from the network.
    ///
    /// With the `openssl` feature OpenSSL checks the signature, and without it the `crrl` crate.
    /// The two must give the same verdict on every input.
    pub fn verify(&self, message: &[u8], signature: &Ed448Signature) -> Result<(), Error> {
        #[cfg(feature = "openssl")]
        return self.verify_with(ossl::verify, message, signature);

        #[cfg(not(feature = "openssl"))]
        self.verify_with(pure::verify, message, signature)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Whether this key encodes a point of order 1, 2 or 4.
    ///
    /// Verification multiplies by the cofactor 4, so under a key of order 4 one signature
    /// verifies for every message, and OpenSSL takes it. No secret derives such a key. The check
    /// sits here, before the backend, so that every backend refuses the four canonical
    /// encodings. The other encodings of these points do not decode under RFC 8032, so each
    /// backend refuses them itself: OpenSSL and crrl do, and the tests pin it.
    /// The small-order check, then `backend`: [`Self::verify`] with the backend of either build.
    /// A build's tests have only one of the two in `verify`, so they call this with the other.
    fn verify_with(
        &self,
        backend: Backend,
        message: &[u8],
        signature: &Ed448Signature,
    ) -> Result<(), Error> {
        if self.has_small_order() {
            return Err(Error::InvalidSignature);
        }
        backend(self, message, signature)
    }

    fn has_small_order(&self) -> bool {
        SMALL_ORDER_KEYS.contains(&self.0)
    }
}

impl Ed448PrivKey {
    pub const LEN: usize = 57;

    /// The tag of a secret key in its [`TaggedBase64`] form.
    pub const TAG: &'static str = "ED448_SIGNING_KEY";

    /// A new random key.
    #[cfg(feature = "openssl")]
    pub fn generate() -> Result<Self, Error> {
        let secret = ossl::random_secret()?;
        Self::try_from(secret.as_slice())
    }

    pub fn sign(&self, message: &[u8]) -> Result<Ed448Signature, Error> {
        #[cfg(feature = "openssl")]
        return ossl::sign(&self.secret[..], message);

        #[cfg(not(feature = "openssl"))]
        {
            let _ = message;
            Err(Error::Unsupported)
        }
    }

    pub fn public_key(&self) -> Ed448PubKey {
        self.public
    }

    /// The key's 57 secret bytes, as RFC 8032 and OpenSSL encode it.
    pub fn to_bytes(&self) -> Zeroizing<Vec<u8>> {
        Zeroizing::new(self.secret.to_vec())
    }

    /// The key in its [`TaggedBase64`] form, for a key file.
    ///
    /// The result holds the secret, and nothing zeroes it, nor any string made from it.
    pub fn to_tagged_base64(&self) -> TaggedBase64 {
        tagged(Self::TAG, &self.to_bytes())
    }
}

impl Ed448Signature {
    pub const LEN: usize = 114;

    /// The tag of a signature in its [`TaggedBase64`] form.
    pub const TAG: &'static str = "ED448_SIG";

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl TryFrom<&[u8]> for Ed448PubKey {
    type Error = Error;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let key = bytes.try_into().map_err(|_| Error::PublicKeyLength {
            expected: Self::LEN,
            actual: bytes.len(),
        })?;
        Ok(Self(key))
    }
}

impl TryFrom<&[u8]> for Ed448PrivKey {
    type Error = Error;

    /// Parses the 57 secret bytes. Any 57 bytes are a key.
    ///
    /// The public key is derived from them, which needs OpenSSL: without the `openssl` feature
    /// this fails with [`Error::Unsupported`].
    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        if bytes.len() != Self::LEN {
            return Err(Error::SecretKeyLength {
                expected: Self::LEN,
                actual: bytes.len(),
            });
        }
        #[cfg(feature = "openssl")]
        {
            let public = ossl::public_key(bytes)?;
            let mut secret = Box::new([0; Self::LEN]);
            secret.copy_from_slice(bytes);
            Ok(Self { secret, public })
        }

        #[cfg(not(feature = "openssl"))]
        Err(Error::Unsupported)
    }
}

impl TryFrom<&[u8]> for Ed448Signature {
    type Error = Error;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let signature = bytes.try_into().map_err(|_| Error::SignatureLength {
            expected: Self::LEN,
            actual: bytes.len(),
        })?;
        Ok(Self(signature))
    }
}

impl TryFrom<&TaggedBase64> for Ed448PrivKey {
    type Error = Error;

    fn try_from(value: &TaggedBase64) -> Result<Self, Self::Error> {
        untagged(Self::TAG, value)?.try_into()
    }
}

crate::tagged_bytes::tagged_base64!(Ed448PubKey, Error);
crate::tagged_bytes::tagged_base64!(Ed448Signature, Error);

impl Display for Ed448PubKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", TaggedBase64::from(self))
    }
}

impl Debug for Ed448PubKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

impl Debug for Ed448PrivKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ed448PrivKey")
            .field("public", &self.public)
            .finish_non_exhaustive()
    }
}

impl Debug for Ed448Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", TaggedBase64::from(self))
    }
}

impl PartialEq for Ed448PrivKey {
    fn eq(&self, other: &Self) -> bool {
        self.public == other.public
    }
}

impl Eq for Ed448PrivKey {}

impl Hash for Ed448PrivKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.public.hash(state);
    }
}

impl Drop for Ed448PrivKey {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

/// The canonical encodings of the points of order 1, 2 and 4: (0, 1), (0, -1), (1, 0) and
/// (-1, 0). RFC 8032 decodes no other encoding of them.
/// A verifier: `ossl::verify` with the `openssl` feature, `pure::verify` without it.
type Backend = fn(&Ed448PubKey, &[u8], &Ed448Signature) -> Result<(), Error>;

const SMALL_ORDER_KEYS: [[u8; Ed448PubKey::LEN]; 4] =
    [IDENTITY, ORDER_TWO, ORDER_FOUR[0], ORDER_FOUR[1]];

/// The identity, (0, 1): y = 1.
const IDENTITY: [u8; Ed448PubKey::LEN] = {
    let mut identity = [0; Ed448PubKey::LEN];
    identity[0] = 1;
    identity
};

/// The point of order 2, (0, -1): y = p - 1, where p = 2^448 - 2^224 - 1.
const ORDER_TWO: [u8; Ed448PubKey::LEN] = {
    let mut minus_one = [0xff; Ed448PubKey::LEN];
    minus_one[0] = 0xfe;
    minus_one[28] = 0xfe;
    minus_one[56] = 0;
    minus_one
};

/// The points of order 4, (1, 0) and (-1, 0): y = 0, and the sign bit says whether x is 1,
/// which is odd, or -1, which is even.
const ORDER_FOUR: [[u8; Ed448PubKey::LEN]; 2] = {
    let mut x_is_one = [0; Ed448PubKey::LEN];
    x_is_one[56] = 0x80;
    [x_is_one, [0; Ed448PubKey::LEN]]
};
