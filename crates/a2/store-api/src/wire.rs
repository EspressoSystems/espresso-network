//! Conversions between the store's types and the proto messages.
//!
//! A client and a server of the store protocol share them.

use std::ops::Range;

use anyhow::Context;
use bytes::Bytes;
use committable::Commitment;
use hotshot_types::data::BlockNumber;
use serde::{Serialize, de::DeserializeOwned};

use crate::{Part, Parts, TransactionLocation, TransactionPlace, TransactionRank, encoding, proto};

/// The largest message the client and the server send or accept.
///
/// A page of memberships holds every registered validator of each of its epochs, so a client
/// keeps such pages under it by their limit.
pub const MAX_MESSAGE_SIZE: usize = 64 * 1024 * 1024;

/// The most payload bytes one message carries.
pub const CHUNK_SIZE: usize = 1024 * 1024;

/// `value` bincode-encoded as consensus nodes exchange it, as the store sends commitments and
/// hashes.
///
/// Values are sent in the store's own [`encoding`].
pub fn encode<T: Serialize>(value: &T) -> anyhow::Result<Bytes> {
    Ok(bincode::serialize(value)?.into())
}

/// The value `bytes` bincode-encodes, as [`encode`] writes it.
pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> anyhow::Result<T> {
    Ok(bincode::deserialize(bytes)?)
}

/// `value` JSON-encoded, as membership values are sent.
pub fn encode_json<T: Serialize>(value: &T) -> anyhow::Result<Bytes> {
    Ok(serde_json::to_vec(value)?.into())
}

/// The value `bytes` JSON-encodes.
pub fn decode_json<T: DeserializeOwned>(bytes: &[u8]) -> anyhow::Result<T> {
    Ok(serde_json::from_slice(bytes)?)
}

/// `part` as the proto names it.
pub fn part_to(part: Part) -> proto::Part {
    match part {
        Part::VidCommon => proto::Part::VidCommon,
        Part::Cert2 => proto::Part::Cert2,
        Part::StateCert => proto::Part::StateCert,
        Part::CertsKnown => proto::Part::CertsKnown,
        Part::PayloadInfo => proto::Part::PayloadInfo,
        Part::Index => proto::Part::Index,
        Part::PayloadStored => proto::Part::PayloadStored,
        Part::State => proto::Part::State,
    }
}

/// The part the proto value `part` names; an error for an unknown part.
pub fn part_from(part: i32) -> anyhow::Result<Part> {
    match proto::Part::try_from(part) {
        Ok(proto::Part::VidCommon) => Ok(Part::VidCommon),
        Ok(proto::Part::Cert2) => Ok(Part::Cert2),
        Ok(proto::Part::StateCert) => Ok(Part::StateCert),
        Ok(proto::Part::CertsKnown) => Ok(Part::CertsKnown),
        Ok(proto::Part::PayloadInfo) => Ok(Part::PayloadInfo),
        Ok(proto::Part::Index) => Ok(Part::Index),
        Ok(proto::Part::PayloadStored) => Ok(Part::PayloadStored),
        Ok(proto::Part::State) => Ok(Part::State),
        Ok(proto::Part::Unspecified) | Err(_) => anyhow::bail!("not a part: {part}"),
    }
}

/// `parts` as sent, each in the store's [`encoding`].
pub fn parts_to(parts: &Parts) -> anyhow::Result<proto::Parts> {
    Ok(proto::Parts {
        payload_info: parts
            .payload_info
            .as_ref()
            .map(encoding::encode)
            .transpose()?,
        payload_index: parts
            .payload_index
            .as_ref()
            .map(encoding::encode)
            .transpose()?,
        vid_common: parts
            .vid_common
            .as_ref()
            .map(encoding::encode)
            .transpose()?,
        cert2: parts.cert2.as_ref().map(encoding::encode).transpose()?,
        state_cert: parts
            .state_cert
            .as_ref()
            .map(encoding::encode)
            .transpose()?,
        certs_known: parts.certs_known,
        state: parts.state.as_ref().map(encoding::encode).transpose()?,
    })
}

/// The parts as received; none if absent.
pub fn parts_from(parts: Option<proto::Parts>) -> anyhow::Result<Parts> {
    let parts = parts.unwrap_or_default();
    Ok(Parts {
        payload_info: encoding::decode_maybe(parts.payload_info).context("payload info")?,
        payload_index: encoding::decode_maybe(parts.payload_index).context("payload index")?,
        vid_common: encoding::decode_maybe(parts.vid_common).context("VID common data")?,
        cert2: encoding::decode_maybe(parts.cert2).context("Certificate2")?,
        state_cert: encoding::decode_maybe(parts.state_cert).context("state certificate")?,
        certs_known: parts.certs_known,
        state: encoding::decode_maybe(parts.state).context("state")?,
    })
}

/// The place as sent.
pub fn place_to(place: &TransactionPlace) -> proto::TransactionPlace {
    proto::TransactionPlace {
        hash: Bytes::copy_from_slice(place.hash.as_ref()),
        height: *place.height,
        position: place.position,
        location: Some(proto::TransactionLocation {
            namespace: place.location.namespace.0,
            index_in_namespace: place.location.index_in_namespace,
            start: place.location.range.start,
            end: place.location.range.end,
        }),
    }
}

/// The place as received.
pub fn place_from(place: proto::TransactionPlace) -> anyhow::Result<TransactionPlace> {
    let location = place
        .location
        .context("a transaction place without location")?;
    let hash =
        <[u8; 32]>::try_from(place.hash.as_ref()).context("a transaction hash of a bad size")?;
    Ok(TransactionPlace {
        hash: Commitment::from_raw(hash),
        height: BlockNumber::new(place.height),
        position: place.position,
        location: TransactionLocation {
            namespace: espresso_types::NamespaceId(location.namespace),
            index_in_namespace: location.index_in_namespace,
            range: location.start..location.end,
        },
    })
}

/// The rank to send.
pub fn rank_to(rank: &TransactionRank) -> proto::TransactionRank {
    proto::TransactionRank {
        height: *rank.height,
        namespace: rank.namespace.0,
        index_in_namespace: rank.index_in_namespace,
    }
}

/// The rank as received.
pub fn rank_from(rank: proto::TransactionRank) -> TransactionRank {
    TransactionRank {
        height: BlockNumber::new(rank.height),
        namespace: espresso_types::NamespaceId(rank.namespace),
        index_in_namespace: rank.index_in_namespace,
    }
}

/// `payload` in chunks of at most [`CHUNK_SIZE`], sharing its bytes.
///
/// An empty payload is one empty chunk.
pub fn chunks(payload: Bytes) -> impl Iterator<Item = Bytes> {
    let ends = (CHUNK_SIZE..payload.len()).step_by(CHUNK_SIZE);
    let starts = std::iter::once(0).chain(ends.clone());
    let ends = ends.chain(std::iter::once(payload.len()));
    starts
        .zip(ends)
        .map(move |(start, end)| payload.slice(start..end))
}

/// `range` as sent.
pub fn range_to(range: &Range<BlockNumber>) -> proto::HeightRange {
    proto::HeightRange {
        start: *range.start,
        end: *range.end,
    }
}

/// The range as received.
pub fn range_from(range: proto::HeightRange) -> Range<BlockNumber> {
    BlockNumber::new(range.start)..BlockNumber::new(range.end)
}

/// `limit` as sent, at most `u32::MAX`.
pub fn limit_to(limit: usize) -> u32 {
    u32::try_from(limit).unwrap_or(u32::MAX)
}

/// The limit as received.
pub fn limit_from(limit: u32) -> usize {
    usize::try_from(limit).unwrap_or(usize::MAX)
}
