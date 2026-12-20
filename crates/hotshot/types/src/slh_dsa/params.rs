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

    /// The tag of a public key in its `TaggedBase64` form.
    ///
    /// Every tag names the parameter set. Sets share key and signature lengths, so the tag is
    /// all that tells a value of one set from a value of another.
    const PUBLIC_KEY_TAG: &'static str;

    /// The tag of a secret key in its `TaggedBase64` form.
    const SECRET_KEY_TAG: &'static str;

    /// The tag of a signature in its `TaggedBase64` form.
    const SIGNATURE_TAG: &'static str;

    /// The tag of a certificate's signatures in their `TaggedBase64` form.
    const CERTIFICATE_TAG: &'static str;

    /// The tag of a dual signature, a BLS and a hybrid (SLH-DSA and Ed448) signature over the same
    /// data, in its `TaggedBase64` form.
    const DUAL_SIGNATURE_TAG: &'static str;

    /// The tag of a dual certificate's BLS aggregate and hybrid signatures in their `TaggedBase64`
    /// form.
    const DUAL_CERTIFICATE_TAG: &'static str;

    /// The tag of a hybrid public key, a key of this set and an Ed448 key, in its `TaggedBase64`
    /// form.
    const HYBRID_PUBLIC_KEY_TAG: &'static str;

    /// The tag of a hybrid signature, a signature of this set and an Ed448 signature of the same
    /// labelled message, in its `TaggedBase64` form.
    const HYBRID_SIGNATURE_TAG: &'static str;

    /// The tag of a hybrid certificate's signatures in their `TaggedBase64` form.
    const HYBRID_CERTIFICATE_TAG: &'static str;

    /// What each half of a hybrid signature signs before the message. It names the construction
    /// and the set, and a `/` ends each part, so no set's label is a prefix of another's.
    const HYBRID_LABEL: &'static [u8];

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
    ($($set:ident: $name:literal, $tag:literal, n = $n:literal, signature = $signature:literal;)*) => {$(
        #[doc = concat!("The parameter set ", $name, ".")]
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $set;

        impl sealed::Sealed for $set {}

        impl ParameterSet for $set {
            type PublicKeyBytes = [u8; 2 * $n];

            const CERTIFICATE_TAG: &'static str = concat!("SLH_DSA_", $tag, "_QC");
            const DUAL_CERTIFICATE_TAG: &'static str =
                concat!("BLS_SLH_DSA_", $tag, "_ED448_QC");
            const DUAL_SIGNATURE_TAG: &'static str = concat!("BLS_SLH_DSA_", $tag, "_ED448_SIG");
            const HYBRID_CERTIFICATE_TAG: &'static str = concat!("SLH_DSA_", $tag, "_ED448_QC");
            const HYBRID_LABEL: &'static [u8] =
                concat!("ESPRESSO-HYBRID-V1/", $name, "/Ed448/").as_bytes();
            const HYBRID_PUBLIC_KEY_TAG: &'static str = concat!("SLH_DSA_", $tag, "_ED448_VER_KEY");
            const HYBRID_SIGNATURE_TAG: &'static str = concat!("SLH_DSA_", $tag, "_ED448_SIG");
            const N: usize = $n;
            const NAME: &'static CStr = nul_terminated(concat!($name, "\0"));
            const PUBLIC_KEY_TAG: &'static str = concat!("SLH_DSA_", $tag, "_VER_KEY");
            const SECRET_KEY_TAG: &'static str = concat!("SLH_DSA_", $tag, "_SIGNING_KEY");
            const SIGNATURE_LEN: usize = $signature;
            const SIGNATURE_TAG: &'static str = concat!("SLH_DSA_", $tag, "_SIG");
        }
    )*};
}

parameter_sets! {
    Sha2_128s: "SLH-DSA-SHA2-128s", "SHA2_128S", n = 16, signature = 7856;
    Sha2_128f: "SLH-DSA-SHA2-128f", "SHA2_128F", n = 16, signature = 17088;
    Sha2_192s: "SLH-DSA-SHA2-192s", "SHA2_192S", n = 24, signature = 16224;
    Sha2_192f: "SLH-DSA-SHA2-192f", "SHA2_192F", n = 24, signature = 35664;
    Sha2_256s: "SLH-DSA-SHA2-256s", "SHA2_256S", n = 32, signature = 29792;
    Sha2_256f: "SLH-DSA-SHA2-256f", "SHA2_256F", n = 32, signature = 49856;
    Shake128s: "SLH-DSA-SHAKE-128s", "SHAKE_128S", n = 16, signature = 7856;
    Shake128f: "SLH-DSA-SHAKE-128f", "SHAKE_128F", n = 16, signature = 17088;
    Shake192s: "SLH-DSA-SHAKE-192s", "SHAKE_192S", n = 24, signature = 16224;
    Shake192f: "SLH-DSA-SHAKE-192f", "SHAKE_192F", n = 24, signature = 35664;
    Shake256s: "SLH-DSA-SHAKE-256s", "SHAKE_256S", n = 32, signature = 29792;
    Shake256f: "SLH-DSA-SHAKE-256f", "SHAKE_256F", n = 32, signature = 49856;
}

/// A parameter set name as OpenSSL takes it. Evaluated at compile time only.
const fn nul_terminated(name: &'static str) -> &'static CStr {
    match CStr::from_bytes_with_nul(name.as_bytes()) {
        Ok(name) => name,
        Err(_) => panic!("a parameter set name ends in its only NUL byte"),
    }
}

mod sealed {
    /// A set must also name its module in `fips205`, which verifies where OpenSSL is not linked.
    pub trait Sealed: super::super::pure::Verify {}
}
