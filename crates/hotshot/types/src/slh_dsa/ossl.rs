//! SLH-DSA through OpenSSL, which implements it from version 3.5.

use openssl::{
    md_ctx::MdCtx,
    pkey::{PKey, Private},
};

use super::{Context, Error, ParameterSet, PublicKey, SecretKey, Signature};

/// A new key: random, or the one `seed` determines.
pub(super) fn generate<P: ParameterSet>(seed: Option<&[u8]>) -> Result<SecretKey<P>, Error> {
    let key = ffi::generate(P::NAME, seed)?;
    secret_key(&key)
}

pub(super) fn sign<P: ParameterSet>(
    key: &SecretKey<P>,
    context: Context<'_>,
    message: &[u8],
) -> Result<Signature<P>, Error> {
    let key = ffi::private_key(P::NAME, &key.to_bytes())?;
    let mut ctx = MdCtx::new()?;
    // SLH-DSA hashes the message itself, so no digest is named.
    ffi::set_context_string(ctx.digest_sign_init(None, &key)?, context)?;
    let mut signature = vec![0; P::SIGNATURE_LEN];
    let len = ctx.digest_sign(message, Some(&mut signature))?;
    signature.truncate(len);
    signature.try_into()
}

pub(super) fn verify<P: ParameterSet>(
    key: &PublicKey<P>,
    context: Context<'_>,
    message: &[u8],
    signature: &Signature<P>,
) -> Result<(), Error> {
    let key = ffi::public_key(P::NAME, key.as_bytes())?;
    let mut ctx = MdCtx::new()?;
    ffi::set_context_string(ctx.digest_verify_init(None, &key)?, context)?;
    // OpenSSL reports a signature that does not verify as an error, not as `false`.
    match ctx.digest_verify(message, signature.as_bytes()) {
        Ok(true) => Ok(()),
        Ok(false) | Err(_) => Err(Error::InvalidSignature),
    }
}

fn secret_key<P: ParameterSet>(key: &PKey<Private>) -> Result<SecretKey<P>, Error> {
    let bytes = zeroize::Zeroizing::new(key.raw_private_key()?);
    // OpenSSL has just derived the public half.
    SecretKey::from_bytes_unchecked(&bytes)
}

/// The calls that the `openssl` crate has no safe form of for SLH-DSA.
///
/// Its `KeyType` names the algorithm of a key built from raw bytes, and has neither an SLH-DSA
/// value nor a public constructor. <https://github.com/rust-openssl/rust-openssl/pull/2656> adds
/// the constructor.
mod ffi {
    use std::{ffi::CStr, ptr};

    use foreign_types::{ForeignType, ForeignTypeRef};
    use openssl::{
        error::ErrorStack,
        pkey::{PKey, Private, Public},
        pkey_ctx::{PkeyCtx, PkeyCtxRef},
    };
    use openssl_sys::{
        EVP_PKEY, EVP_PKEY_CTX_new_from_name, EVP_PKEY_CTX_set_params,
        EVP_PKEY_new_raw_private_key_ex, EVP_PKEY_new_raw_public_key_ex, OSSL_PARAM_construct_end,
        OSSL_PARAM_construct_octet_string,
    };
    use zeroize::Zeroizing;

    use super::Context;

    /// The name of the key generation parameter that holds the seed
    /// (`OSSL_PKEY_PARAM_SLH_DSA_SEED`).
    const SEED: &CStr = c"seed";

    /// The name of the signature parameter that holds the context string
    /// (`OSSL_SIGNATURE_PARAM_CONTEXT_STRING`).
    const CONTEXT_STRING: &CStr = c"context-string";

    pub(super) fn public_key(algorithm: &CStr, raw: &[u8]) -> Result<PKey<Public>, ErrorStack> {
        openssl::init();
        // SAFETY: `algorithm` is NUL-terminated and `raw` is readable for `raw.len()` bytes.
        // OpenSSL copies both. A null library context and a null property query select the
        // defaults. The result is null or a key that the caller owns.
        unsafe {
            owned(EVP_PKEY_new_raw_public_key_ex(
                ptr::null_mut(),
                algorithm.as_ptr(),
                ptr::null(),
                raw.as_ptr(),
                raw.len(),
            ))
        }
    }

    pub(super) fn private_key(algorithm: &CStr, raw: &[u8]) -> Result<PKey<Private>, ErrorStack> {
        openssl::init();
        // SAFETY: as for `public_key`.
        unsafe {
            owned(EVP_PKEY_new_raw_private_key_ex(
                ptr::null_mut(),
                algorithm.as_ptr(),
                ptr::null(),
                raw.as_ptr(),
                raw.len(),
            ))
        }
    }

    pub(super) fn generate(
        algorithm: &CStr,
        seed: Option<&[u8]>,
    ) -> Result<PKey<Private>, ErrorStack> {
        let mut ctx = keygen_ctx(algorithm)?;
        ctx.keygen_init()?;
        if let Some(seed) = seed {
            set_octet_string(&mut ctx, SEED, &mut Zeroizing::new(seed.to_vec()))?;
        }
        ctx.keygen()
    }

    /// Makes `ctx` sign or verify under `context`. A new signing context has the empty one.
    pub(super) fn set_context_string<T>(
        ctx: &mut PkeyCtxRef<T>,
        context: Context<'_>,
    ) -> Result<(), ErrorStack> {
        if context == Context::EMPTY {
            return Ok(());
        }
        set_octet_string(ctx, CONTEXT_STRING, &mut context.as_bytes().to_vec())
    }

    fn keygen_ctx(algorithm: &CStr) -> Result<PkeyCtx<()>, ErrorStack> {
        openssl::init();
        // SAFETY: `algorithm` is NUL-terminated, and OpenSSL does not keep the pointer. A null
        // library context and a null property query select the defaults.
        let ctx =
            unsafe { EVP_PKEY_CTX_new_from_name(ptr::null_mut(), algorithm.as_ptr(), ptr::null()) };
        if ctx.is_null() {
            return Err(ErrorStack::get());
        }
        // SAFETY: `ctx` is not null, and the call above passed its ownership to us.
        Ok(unsafe { PkeyCtx::from_ptr(ctx) })
    }

    /// Sets the parameter `name` of `ctx` to `value`.
    ///
    /// `OSSL_PARAM` takes a mutable pointer, though setting a parameter only reads it, so the
    /// caller passes a copy it owns.
    fn set_octet_string<T>(
        ctx: &mut PkeyCtxRef<T>,
        name: &CStr,
        value: &mut [u8],
    ) -> Result<(), ErrorStack> {
        // SAFETY: `name` is NUL-terminated, and `value` is valid for `value.len()` bytes. Both
        // outlive `params`, which ends with the end marker that OpenSSL reads up to. OpenSSL
        // copies the value before `EVP_PKEY_CTX_set_params` returns.
        let set = unsafe {
            let params = [
                OSSL_PARAM_construct_octet_string(
                    name.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                ),
                OSSL_PARAM_construct_end(),
            ];
            EVP_PKEY_CTX_set_params(ctx.as_ptr(), params.as_ptr())
        };
        if set <= 0 {
            return Err(ErrorStack::get());
        }
        Ok(())
    }

    /// Takes ownership of a key that OpenSSL has just returned.
    ///
    /// # Safety
    ///
    /// `key` is null, or a valid key that nothing else owns.
    unsafe fn owned<T>(key: *mut EVP_PKEY) -> Result<PKey<T>, ErrorStack> {
        if key.is_null() {
            return Err(ErrorStack::get());
        }
        // SAFETY: `key` is not null, so by the caller's contract it is valid and ours.
        Ok(unsafe { PKey::from_ptr(key) })
    }
}
