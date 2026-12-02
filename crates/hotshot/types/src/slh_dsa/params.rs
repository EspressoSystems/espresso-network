//! The parameter sets of FIPS 205.

use std::{ffi::CStr, fmt::Debug, hash::Hash};

/// One of the twelve SLH-DSA parameter sets of FIPS 205, Table 2.
///
/// Keys and signatures of different sets are different types, so they cannot be mixed.
pub trait ParameterSet:
    sealed::Sealed + Copy + Debug + Eq + Hash + Ord + Send + Sync + 'static
{
    /// The set's name in FIPS 205, which is also the name OpenSSL knows it by.
    const NAME: &'static CStr;

    /// The security parameter `n`, in bytes.
    const N: usize;

    /// Length of a signature, in bytes.
    const SIGNATURE_LEN: usize;

    /// Length of a public key, in bytes: `PK.seed` and `PK.root`.
    const PUBLIC_KEY_LEN: usize = 2 * Self::N;

    /// Length of a secret key, in bytes: `SK.seed`, `SK.prf` and the public key.
    const SECRET_KEY_LEN: usize = 4 * Self::N;

    /// Length of the seed a key is generated from, in bytes: `SK.seed`, `SK.prf` and `PK.seed`.
    const SEED_LEN: usize = 3 * Self::N;

    /// The bytes of a public key, `[u8; Self::PUBLIC_KEY_LEN]`.
    ///
    /// An array keeps the public key `Copy`.
    type PublicKeyBytes: Copy
        + Debug
        + Eq
        + Hash
        + Ord
        + Send
        + Sync
        + AsRef<[u8]>
        + for<'a> TryFrom<&'a [u8]>;
}

macro_rules! parameter_sets {
    ($($set:ident: $name:literal, n = $n:literal, signature = $signature:literal;)*) => {$(
        #[doc = concat!("The parameter set ", $name, ".")]
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $set;

        impl sealed::Sealed for $set {}

        impl ParameterSet for $set {
            type PublicKeyBytes = [u8; 2 * $n];

            const N: usize = $n;
            const NAME: &'static CStr = nul_terminated(concat!($name, "\0"));
            const SIGNATURE_LEN: usize = $signature;
        }
    )*};
}

parameter_sets! {
    Sha2_128s: "SLH-DSA-SHA2-128s", n = 16, signature = 7856;
    Sha2_128f: "SLH-DSA-SHA2-128f", n = 16, signature = 17088;
    Sha2_192s: "SLH-DSA-SHA2-192s", n = 24, signature = 16224;
    Sha2_192f: "SLH-DSA-SHA2-192f", n = 24, signature = 35664;
    Sha2_256s: "SLH-DSA-SHA2-256s", n = 32, signature = 29792;
    Sha2_256f: "SLH-DSA-SHA2-256f", n = 32, signature = 49856;
    Shake128s: "SLH-DSA-SHAKE-128s", n = 16, signature = 7856;
    Shake128f: "SLH-DSA-SHAKE-128f", n = 16, signature = 17088;
    Shake192s: "SLH-DSA-SHAKE-192s", n = 24, signature = 16224;
    Shake192f: "SLH-DSA-SHAKE-192f", n = 24, signature = 35664;
    Shake256s: "SLH-DSA-SHAKE-256s", n = 32, signature = 29792;
    Shake256f: "SLH-DSA-SHAKE-256f", n = 32, signature = 49856;
}

/// A parameter set name as OpenSSL takes it. Evaluated at compile time only.
const fn nul_terminated(name: &'static str) -> &'static CStr {
    match CStr::from_bytes_with_nul(name.as_bytes()) {
        Ok(name) => name,
        Err(_) => panic!("a parameter set name ends in its only NUL byte"),
    }
}

mod sealed {
    pub trait Sealed {}
}
