//! Ed448 through the safe API of the `openssl` crate.

use openssl::{
    pkey::{Id, PKey},
    sign::{Signer, Verifier},
};
use zeroize::Zeroizing;

use super::{Ed448PubKey, Ed448Signature, Error};

/// 57 random bytes from OpenSSL's generator, the secret of a new key.
pub(super) fn random_secret() -> Result<Zeroizing<Vec<u8>>, Error> {
    let key = PKey::generate_ed448()?;
    Ok(Zeroizing::new(key.raw_private_key()?))
}

/// The public key that the secret bytes `secret` derive.
pub(super) fn public_key(secret: &[u8]) -> Result<Ed448PubKey, Error> {
    let key = PKey::private_key_from_raw_bytes(secret, Id::ED448)?;
    Ed448PubKey::try_from(key.raw_public_key()?.as_slice())
}

/// Signs under the empty context string, the only one that the safe API offers.
pub(super) fn sign(secret: &[u8], message: &[u8]) -> Result<Ed448Signature, Error> {
    let key = PKey::private_key_from_raw_bytes(secret, Id::ED448)?;
    // Ed448 hashes the message itself, so no digest is named.
    let signature = Signer::new_without_digest(&key)?.sign_oneshot_to_vec(message)?;
    Ed448Signature::try_from(signature.as_slice())
}

pub(super) fn verify(
    key: &Ed448PubKey,
    message: &[u8],
    signature: &Ed448Signature,
) -> Result<(), Error> {
    // OpenSSL checks only the length of a raw key, and decodes the point when it verifies.
    let key = PKey::public_key_from_raw_bytes(key.as_bytes(), Id::ED448)?;
    // A signature that does not verify, or a key that encodes no point, gives `false`. An error
    // is a failure of OpenSSL itself.
    let verified =
        Verifier::new_without_digest(&key)?.verify_oneshot(signature.as_bytes(), message)?;
    if verified {
        Ok(())
    } else {
        Err(Error::InvalidSignature)
    }
}
