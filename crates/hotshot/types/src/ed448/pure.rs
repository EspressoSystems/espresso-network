//! Ed448 verification through the `crrl` crate, which is plain Rust.
//!
//! This is the verifier of a build without OpenSSL, such as a zkVM guest. Verification only:
//! signing and deriving a public key stay with OpenSSL.
//!
//! A build with OpenSSL compiles this module too, though only its tests call it. Cargo cannot
//! leave `crrl` out of that build, and would report it as an unused dependency.

use super::{Ed448PubKey, Ed448Signature, Error, IDENTITY, ORDER_TWO};

/// The encodings of the two points with x = 0, the identity and the point of order 2.
///
/// OpenSSL's decoder refuses them, as a key and as R, and crrl's takes them. Their other
/// encodings are not canonical, and both refuse those.
const X_ZERO: [[u8; Ed448PubKey::LEN]; 2] = [IDENTITY, ORDER_TWO];

/// Checks what `ossl::verify` checks: a signature of pure Ed448 (not Ed448ph) under the empty
/// context string. The two must give the same verdict on every input.
#[cfg_attr(all(feature = "openssl", not(test)), allow(dead_code))]
pub(super) fn verify(
    key: &Ed448PubKey,
    message: &[u8],
    signature: &Ed448Signature,
) -> Result<(), Error> {
    // A key is 57 bytes, the encoding itself; a signature starts with the 57 bytes of R.
    let x_is_zero = |bytes: &[u8]| X_ZERO.iter().any(|point| bytes.starts_with(point));
    if x_is_zero(key.as_bytes()) || x_is_zero(signature.as_bytes()) {
        return Err(Error::InvalidSignature);
    }

    let verified = crrl::ed448::PublicKey::decode(key.as_bytes())
        .is_some_and(|key| key.verify_raw(signature.as_bytes(), message));
    if verified {
        Ok(())
    } else {
        Err(Error::InvalidSignature)
    }
}
