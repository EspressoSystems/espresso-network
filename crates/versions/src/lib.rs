use std::{borrow::Cow, fmt, ops::Deref};

use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, DeserializeOwned},
};
pub use vbs::version::Version;

pub use crate::depth::deserialize_limited;

mod depth;

// Known versions:

pub const VERSION_0_0: Version = version(0, 0);
pub const VERSION_0_1: Version = version(0, 1);
pub const FEE_VERSION: Version = version(0, 2);
pub const EPOCH_VERSION: Version = version(0, 3);
pub const DRB_AND_HEADER_UPGRADE_VERSION: Version = version(0, 4);
pub const EPOCH_REWARD_VERSION: Version = version(0, 5);
pub const DRB_FIX_VERSION: Version = version(0, 5);
pub const NEW_PROTOCOL_VERSION: Version = version(0, 6);
pub const TIMEOUT_EPOCH_VERSION: Version = version(0, 7);
pub const NO_BUILDER_COMMITMENT_VERSION: Version = version(0, 7);
// The LargeBlock chain-config change ships in the same upgrade as the timeout-epoch binding.
pub const LARGE_BLOCK_VERSION: Version = TIMEOUT_EPOCH_VERSION;
// The stake table's canonical order also ships in that upgrade: from it on, equal stakes are
// ranked by account address and the active validators are listed by address.
pub const CANONICAL_STAKE_TABLE_ORDER_VERSION: Version = TIMEOUT_EPOCH_VERSION;
// The signing version: an epoch whose active set is selected at a root header of this version or
// later signs with SLH-DSA. It stays above `MAX_SUPPORTED_VERSION` until the switch is complete.
pub const SLH_DSA_VERSION: Version = version(0, 8);
pub const MAX_SUPPORTED_VERSION: Version = TIMEOUT_EPOCH_VERSION;
// A node must not accept an upgrade to the signing version before it can sign with SLH-DSA.
const _: () = assert!(
    MAX_SUPPORTED_VERSION.major == SLH_DSA_VERSION.major
        && MAX_SUPPORTED_VERSION.minor < SLH_DSA_VERSION.minor
);

// Known upgrade hashes:

const UPGRADE_HASH: UpgradeHash<'static> = UpgradeHash::borrowed(&[
    1, 0, 1, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0,
]);

/// Version constructor.
pub const fn version(major: u16, minor: u16) -> Version {
    Version { major, minor }
}

/// Serialize a `Version` and a value.
pub fn encode<T>(v: Version, val: T) -> Result<Vec<u8>, VersionError>
where
    T: Serialize,
{
    let mut buf = Version::serialize(&v);
    bincode::serialize_into(&mut buf, &val)?;
    Ok(buf)
}

/// Deserialize a `Version` and a value.
pub fn decode<T>(bytes: &[u8]) -> Result<(Version, T), VersionError>
where
    T: DeserializeOwned,
{
    let (version, bytes) = Version::deserialize(bytes).map_err(|_| VersionError::Decode)?;
    let value = deserialize_limited(bytes)?;
    Ok((version, value))
}

/// A version upgrade from some base to some target version.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[non_exhaustive]
pub struct Upgrade {
    pub base: Version,
    pub target: Version,
}

impl Upgrade {
    pub const fn new(base: Version, target: Version) -> Self {
        assert! {
            base.major < target.major || (base.major == target.major && base.minor <= target.minor)
        }
        Self { base, target }
    }

    /// A version upgrade where `base` == `target`.
    pub const fn trivial(base: Version) -> Self {
        Self { base, target: base }
    }

    /// Get the upgrade hash of this `base`, `target` pair.
    pub const fn hash(&self) -> UpgradeHash<'_> {
        // Currently only one upgrade hash is used. Eventually there could
        // be a `match (base, target) { ... }` here that returns a unique
        // hash per combination, or else some default hash.
        UPGRADE_HASH
    }
}

impl fmt::Display for Upgrade {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} -> {}", self.base, self.target)
    }
}

impl From<Version> for Upgrade {
    fn from(v: Version) -> Self {
        Self::trivial(v)
    }
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UpgradeHash<'a>(Cow<'a, [u8; 32]>);

impl<'a> UpgradeHash<'a> {
    pub const fn borrowed(hash: &'a [u8; 32]) -> Self {
        Self(Cow::Borrowed(hash))
    }

    pub fn new(hash: [u8; 32]) -> Self {
        Self(Cow::Owned(hash))
    }
}

impl<'a> From<UpgradeHash<'a>> for [u8; 32] {
    fn from(value: UpgradeHash) -> Self {
        *value.0
    }
}

impl<'a> From<&UpgradeHash<'a>> for [u8; 32] {
    fn from(value: &UpgradeHash) -> Self {
        *value.0
    }
}

impl<'a> From<UpgradeHash<'a>> for Vec<u8> {
    fn from(value: UpgradeHash) -> Self {
        value.0.to_vec()
    }
}

impl<'a> From<&UpgradeHash<'a>> for Vec<u8> {
    fn from(value: &UpgradeHash) -> Self {
        value.0.to_vec()
    }
}

impl<'a> Deref for UpgradeHash<'a> {
    type Target = [u8; 32];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum VersionError {
    #[error("failed to decode version")]
    Decode,

    #[error("bincode error: {0}")]
    Bincode(#[from] bincode::Error),

    #[error("invalid version {0}, expected \"major.minor\"")]
    Parse(String),
}

/// Parse a `Version` from its `"{major}.{minor}"` `Display` format.
pub fn parse_version(s: &str) -> Result<Version, VersionError> {
    let (major, minor) = s
        .split_once('.')
        .ok_or_else(|| VersionError::Parse(s.to_owned()))?;
    let major = major
        .parse()
        .map_err(|_| VersionError::Parse(s.to_owned()))?;
    let minor = minor
        .parse()
        .map_err(|_| VersionError::Parse(s.to_owned()))?;
    Ok(Version { major, minor })
}

// `vbs::version::Version` derives serde's `Serialize` and `Deserialize` traits
// without customisation. Here we want to render major and minor versions as
// "{major}.{minor}" and also deserialise them this way. We use this
// `UpgradeShadow` type to map from and to `Upgrade` and implement our custom
// format for human readable encodings and fall back to the generic implementation
// otherwise.

#[derive(Serialize, Deserialize)]
struct UpgradeShadow<T> {
    base: T,
    target: T,
}

impl Serialize for Upgrade {
    fn serialize<S>(&self, s: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let show = |Version { major, minor }: Version| format!("{major}.{minor}");

        if s.is_human_readable() {
            let us = UpgradeShadow {
                base: show(self.base),
                target: show(self.target),
            };
            us.serialize(s)
        } else {
            let us = UpgradeShadow {
                base: self.base,
                target: self.target,
            };
            us.serialize(s)
        }
    }
}

impl<'de> Deserialize<'de> for Upgrade {
    fn deserialize<D>(d: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        if d.is_human_readable() {
            let us: UpgradeShadow<Cow<'de, str>> = UpgradeShadow::deserialize(d)?;
            Ok(Upgrade {
                base: parse_version(&us.base).map_err(de::Error::custom)?,
                target: parse_version(&us.target).map_err(de::Error::custom)?,
            })
        } else {
            let us: UpgradeShadow<Version> = UpgradeShadow::deserialize(d)?;
            Ok(Upgrade {
                base: us.base,
                target: us.target,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, fmt::Debug};

    use quickcheck::{Arbitrary, Gen, QuickCheck};
    use serde::{Deserialize, Serialize, de::DeserializeOwned};
    use vbs::{
        BinarySerializer,
        version::{StaticVersion, StaticVersionType},
    };

    use super::{
        DRB_AND_HEADER_UPGRADE_VERSION, EPOCH_VERSION, NEW_PROTOCOL_VERSION, TIMEOUT_EPOCH_VERSION,
        Version, VersionError, decode, encode, parse_version, version,
    };

    /// Ensure our `encode`/`decode` matches `vbs`'s.
    fn check_encoding<T, V>(sample: &T)
    where
        T: Serialize + DeserializeOwned + Debug + PartialEq,
        V: StaticVersionType,
    {
        let v = version(V::MAJOR, V::MINOR);

        let our_bytes = encode(v, sample).unwrap();
        let vbs_bytes = vbs::Serializer::<V>::serialize(sample).unwrap();

        assert_eq!(our_bytes, vbs_bytes);

        let (our_version, our_value) = decode::<T>(&vbs_bytes).unwrap();
        let vbs_value: T = vbs::Serializer::<V>::deserialize(&our_bytes).unwrap();

        assert_eq!(our_version, v);
        assert_eq!(our_value, *sample);
        assert_eq!(vbs_value, *sample);
    }

    #[derive(Serialize, Deserialize, PartialEq, Debug, Clone)]
    struct Sample {
        a: u64,
        b: String,
        c: Vec<Sample>,
        d: HashMap<String, Sample>,
    }

    impl Arbitrary for Sample {
        fn arbitrary(g: &mut Gen) -> Self {
            let g = &mut Gen::new(g.size().saturating_sub(1));
            Sample {
                a: Arbitrary::arbitrary(g),
                b: Arbitrary::arbitrary(g),
                c: Arbitrary::arbitrary(g),
                d: Arbitrary::arbitrary(g),
            }
        }
    }

    #[test]
    fn check_encodings() {
        fn prop_identical_encoding(s: Sample) {
            check_encoding::<_, StaticVersion<0, 0>>(&s);
            check_encoding::<_, StaticVersion<0, 1>>(&s);
            check_encoding::<_, StaticVersion<0, 2>>(&s);
            check_encoding::<_, StaticVersion<0, 3>>(&s);
            check_encoding::<_, StaticVersion<0, 4>>(&s);
            check_encoding::<_, StaticVersion<0, 5>>(&s);
            check_encoding::<_, StaticVersion<0, 6>>(&s);
            check_encoding::<_, StaticVersion<0, 7>>(&s);
        }

        QuickCheck::new()
            .rng(Gen::new(4))
            .quickcheck(prop_identical_encoding as fn(_))
    }

    #[test]
    fn decode_rejects_deeply_nested_input() {
        #[derive(Debug, Deserialize)]
        #[expect(dead_code, reason = "only ever decoded")]
        enum Nest {
            End,
            Inner(Box<Nest>),
        }

        let end = 0u32.to_le_bytes();
        let inner = 1u32.to_le_bytes();
        let mut bytes = Version::serialize(&version(0, 1));
        bytes.extend(inner.repeat(1_000));
        bytes.extend(end);

        let err = decode::<Nest>(&bytes).unwrap_err();
        assert!(err.to_string().contains("nested more than"), "{err}");
    }

    #[test]
    fn parse_version_roundtrip() {
        for v in [
            EPOCH_VERSION,
            NEW_PROTOCOL_VERSION,
            TIMEOUT_EPOCH_VERSION,
            DRB_AND_HEADER_UPGRADE_VERSION,
            version(0, 0),
            version(u16::MAX, u16::MAX),
        ] {
            assert_eq!(parse_version(&v.to_string()).unwrap(), v);
        }
    }

    #[test]
    fn parse_version_errors() {
        for s in ["", "1", "abc.1", "1.abc", "1.2.3", "."] {
            match parse_version(s) {
                Err(VersionError::Parse(got)) => assert_eq!(got, s),
                other => panic!("expected Parse error for {s:?}, got {other:?}"),
            }
        }
    }
}
