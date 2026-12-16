//! SLH-DSA verification through the `fips205` crate, which is plain Rust.
//!
//! This is the verifier of a build without OpenSSL, such as a zkVM guest. Verification only:
//! signing and key generation stay with OpenSSL.
//!
//! A build with OpenSSL compiles this module too, though only its tests call it. Cargo cannot
//! leave `fips205` out of that build, and would report it as an unused dependency.

use fips205::traits::{SerDes, Verifier};

use super::{Error, ParameterSet, PublicKey, Signature};

/// The empty context string, which OpenSSL signs and verifies under unless told otherwise.
const CONTEXT: &[u8] = b"";

/// Checks what `ossl::verify` checks: a signature of the pure (not pre-hashed) variant, under
/// the empty context string.
#[cfg_attr(all(feature = "openssl", not(test)), allow(dead_code))]
pub(super) fn verify<P: ParameterSet>(
    key: &PublicKey<P>,
    message: &[u8],
    signature: &Signature<P>,
) -> Result<(), Error> {
    if P::verify(key.as_bytes(), message, signature.as_bytes()) {
        Ok(())
    } else {
        Err(Error::InvalidSignature)
    }
}

/// A parameter set that `fips205` verifies.
///
/// The trait that seals [`ParameterSet`] requires it, so the compiler checks that every set
/// names its `fips205` module.
pub trait Verify {
    /// Whether `signature` signs `message` under `key`. False for a key or a signature of
    /// another length.
    fn verify(key: &[u8], message: &[u8], signature: &[u8]) -> bool;
}

macro_rules! verify_with {
    ($($set:ident: $module:ident;)*) => {$(
        impl Verify for super::$set {
            fn verify(key: &[u8], message: &[u8], signature: &[u8]) -> bool {
                let (Ok(key), Ok(signature)) = (key.try_into(), signature.try_into()) else {
                    return false;
                };
                // `fips205` takes any bytes of the right length as a public key, as OpenSSL does.
                fips205::$module::PublicKey::try_from_bytes(key)
                    .is_ok_and(|key| key.verify(message, signature, CONTEXT))
            }
        }
    )*};
}

verify_with! {
    Sha2_128s: slh_dsa_sha2_128s;
    Sha2_128f: slh_dsa_sha2_128f;
    Sha2_192s: slh_dsa_sha2_192s;
    Sha2_192f: slh_dsa_sha2_192f;
    Sha2_256s: slh_dsa_sha2_256s;
    Sha2_256f: slh_dsa_sha2_256f;
    Shake128s: slh_dsa_shake_128s;
    Shake128f: slh_dsa_shake_128f;
    Shake192s: slh_dsa_shake_192s;
    Shake192f: slh_dsa_shake_192f;
    Shake256s: slh_dsa_shake_256s;
    Shake256f: slh_dsa_shake_256f;
}
