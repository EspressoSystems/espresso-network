//! Raw bytes under a [`TaggedBase64`] tag.
//!
//! Keys and signatures that hold raw bytes serialize through a tag that names their scheme, as
//! BLS keys and signatures do, so a reader can tell the schemes apart by the tag.

use tagged_base64::TaggedBase64;

/// A tagged value whose tag is not the one expected.
#[derive(Debug)]
pub(crate) struct TagMismatch {
    pub(crate) expected: &'static str,
    pub(crate) actual: String,
}

/// `bytes` under `tag`.
///
/// # Panics
/// If `tag` is not a valid base64 tag. Callers pass the constant tags of this crate.
pub(crate) fn tagged(tag: &str, bytes: &[u8]) -> TaggedBase64 {
    TaggedBase64::new(tag, bytes).expect("the tags of this crate are valid base64 tags")
}

/// The bytes of `value`, if its tag is `tag`.
pub(crate) fn untagged<'a>(
    tag: &'static str,
    value: &'a TaggedBase64,
) -> Result<&'a [u8], TagMismatch> {
    if value.tag() != tag {
        return Err(TagMismatch {
            expected: tag,
            actual: value.tag(),
        });
    }
    Ok(value.as_ref())
}

/// Gives a type its [`TaggedBase64`] form, and serde through it: a string in human-readable
/// formats, and the tag with the bytes in binary ones.
///
/// The type needs a `TAG` constant, an `as_bytes` method, and `TryFrom<&[u8]>` with the error
/// type given here, which must also convert from [`TagMismatch`]. A type generic over one
/// parameter names it with its bound:
///
/// ```ignore
/// tagged_base64!(PublicKey<P: ParameterSet>, Error);
/// tagged_base64!(Ed448PubKey, Error);
/// ```
///
/// A type that holds its parts apart has no slice of its bytes to lend. It names the method that
/// builds them instead, which may return a `Vec<u8>` or an array:
///
/// ```ignore
/// tagged_base64!(HybridSignature, Error, to_bytes);
/// ```
macro_rules! tagged_base64 {
    ($ty:ident $(<$p:ident: $bound:path>)?, $error:ty) => {
        $crate::tagged_bytes::tagged_base64!($ty $(<$p: $bound>)?, $error, as_bytes);
    };
    ($ty:ident $(<$p:ident: $bound:path>)?, $error:ty, $bytes:ident) => {
        impl$(<$p: $bound>)? From<&$ty$(<$p>)?> for ::tagged_base64::TaggedBase64 {
            fn from(value: &$ty$(<$p>)?) -> Self {
                $crate::tagged_bytes::tagged($ty$(::<$p>)?::TAG, &value.$bytes())
            }
        }

        impl$(<$p: $bound>)? From<$ty$(<$p>)?> for ::tagged_base64::TaggedBase64 {
            fn from(value: $ty$(<$p>)?) -> Self {
                (&value).into()
            }
        }

        impl$(<$p: $bound>)? TryFrom<&::tagged_base64::TaggedBase64> for $ty$(<$p>)? {
            type Error = $error;

            fn try_from(value: &::tagged_base64::TaggedBase64) -> Result<Self, Self::Error> {
                $crate::tagged_bytes::untagged(Self::TAG, value)?.try_into()
            }
        }

        impl$(<$p: $bound>)? ::serde::Serialize for $ty$(<$p>)? {
            fn serialize<S: ::serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                ::serde::Serialize::serialize(&::tagged_base64::TaggedBase64::from(self), serializer)
            }
        }

        impl<'de $(, $p: $bound)?> ::serde::Deserialize<'de> for $ty$(<$p>)? {
            fn deserialize<D: ::serde::Deserializer<'de>>(
                deserializer: D,
            ) -> Result<Self, D::Error> {
                let value =
                    <::tagged_base64::TaggedBase64 as ::serde::Deserialize>::deserialize(deserializer)?;
                Self::try_from(&value).map_err(<D::Error as ::serde::de::Error>::custom)
            }
        }
    };
}

pub(crate) use tagged_base64;
