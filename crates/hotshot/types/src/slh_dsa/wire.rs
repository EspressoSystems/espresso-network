//! The binary form of a [`TaggedBase64`], written and read in one piece.
//!
//! In binary formats a `TaggedBase64` serializes as one byte string: the tag and the value, each
//! after its length as a little-endian `u64`, then a checksum byte. Going through a
//! `TaggedBase64` copies the value twice and hands it to the serializer one byte at a time, and
//! the deserializer reads it back one byte at a time. A certificate's value is the signatures of a
//! quorum, megabytes, so this module writes and reads the same bytes in one piece. Human-readable
//! formats keep the `TaggedBase64` string.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_bytes::{ByteBuf, Bytes};
use tagged_base64::TaggedBase64;

use super::{Error, tagged, untagged};

/// A value under a tag, serialized as the [`TaggedBase64`] of its parts joined.
pub(super) struct Tagged<'a> {
    pub(super) tag: &'static str,
    pub(super) parts: &'a [&'a [u8]],
}

/// A tagged value as deserialized, before its tag is checked.
///
/// The binary form is read in one piece. From a slice, bincode checks the block's length against
/// the input first. From an `io::Read` it allocates the declared length before reading, as it does
/// for every `String`, so decode untrusted input from a slice.
pub(super) enum TaggedValue {
    /// The bytes of a binary `TaggedBase64`.
    Binary(Vec<u8>),
    /// A `TaggedBase64` from a human-readable format.
    Text(TaggedBase64),
}

impl Serialize for Tagged<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            tagged(self.tag, &self.parts.concat()).serialize(serializer)
        } else {
            // In bincode, a byte string is written as the `Vec<u8>` that `TaggedBase64` writes.
            Bytes::new(&self.encode()).serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for TaggedValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            TaggedBase64::deserialize(deserializer).map(Self::Text)
        } else {
            ByteBuf::deserialize(deserializer).map(|bytes| Self::Binary(bytes.into_vec()))
        }
    }
}

impl TaggedValue {
    /// The value under `tag`.
    ///
    /// A binary value is read as `TaggedBase64` reads it: the tag and both lengths are checked,
    /// the checksum is not, and bytes after the checksum are ignored. Unlike `TaggedBase64`, a
    /// length is checked against the bytes present before anything is read for it.
    pub(super) fn untagged(&self, tag: &'static str) -> Result<&[u8], Error> {
        match self {
            Self::Text(tagged) => untagged(tag, tagged),
            Self::Binary(bytes) => {
                let mut rest = bytes.as_slice();
                let actual = take_field(&mut rest, "tag")?;
                if actual != tag.as_bytes() {
                    return Err(Error::Tag {
                        expected: tag,
                        actual: String::from_utf8_lossy(actual).into_owned(),
                    });
                }
                let value = take_field(&mut rest, "value")?;
                take(&mut rest, 1, "checksum")?;
                Ok(value)
            },
        }
    }
}

impl Tagged<'_> {
    fn encode(&self) -> Vec<u8> {
        let len = self.parts.iter().map(|part| part.len()).sum::<usize>();
        let mut bytes = Vec::with_capacity(2 * LENGTH + self.tag.len() + len + 1);
        bytes.extend_from_slice(&(self.tag.len() as u64).to_le_bytes());
        bytes.extend_from_slice(self.tag.as_bytes());
        bytes.extend_from_slice(&(len as u64).to_le_bytes());
        for part in self.parts {
            bytes.extend_from_slice(part);
        }
        bytes.push(self.checksum(len));
        bytes
    }

    /// The checksum `TaggedBase64` stores: a CRC-8 of the tag and the value, XORed with the
    /// value's length.
    fn checksum(&self, len: usize) -> u8 {
        let mut crc = crc_any::CRC::crc8();
        crc.digest(self.tag.as_bytes());
        for part in self.parts {
            crc.digest(part);
        }
        (crc.get_crc() as u8) ^ (len as u8)
    }
}

/// The size of a length in the binary form.
const LENGTH: usize = size_of::<u64>();

/// Reads a field written as its length, a little-endian `u64`, then its bytes.
fn take_field<'a>(rest: &mut &'a [u8], field: &'static str) -> Result<&'a [u8], Error> {
    let len = take(rest, LENGTH, field)?;
    let len = u64::from_le_bytes(len.try_into().expect("take returns LENGTH bytes"));
    let len = usize::try_from(len).map_err(|_| Error::Truncated(field))?;
    take(rest, len, field)
}

fn take<'a>(rest: &mut &'a [u8], len: usize, field: &'static str) -> Result<&'a [u8], Error> {
    let (head, tail) = rest.split_at_checked(len).ok_or(Error::Truncated(field))?;
    *rest = tail;
    Ok(head)
}
