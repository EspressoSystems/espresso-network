//! Chain records as the chain service sends them.

use bytes::Bytes;
use hotshot_types::data::BlockNumber;
use store_api::{Part, Record};

use crate::proto;

/// The most heights one request of the chain service covers.
///
/// A record holds no payload, so it is kilobytes at most.
pub const RECORD_RANGE_LIMIT: u64 = 1000;

/// `record` as the chain service sends it.
///
/// The VID common data is left out if `skip_vid_common`.
pub fn to_proto(record: Record, skip_vid_common: bool) -> proto::Record {
    let mut sent = proto::Record {
        height: *record.height,
        item: record.item,
        ..Default::default()
    };
    for (part, data) in record.parts {
        let data = Some(data);
        match part {
            Part::VidCommon if !skip_vid_common => sent.vid_common = data,
            Part::VidCommon => {},
            Part::Cert2 => sent.cert2 = data,
            Part::StateCert => sent.state_cert = data,
            Part::CertsKnown => sent.certs_known = true,
            Part::PayloadInfo => sent.payload_info = data,
            // A record leaves it out: the receiver's writer computes it from the payload.
            Part::Index => {},
        }
    }
    sent
}

/// `record` as the chain service received it.
pub fn from_proto(record: proto::Record) -> Record {
    let parts = [
        (Part::VidCommon, record.vid_common),
        (Part::Cert2, record.cert2),
        (Part::StateCert, record.state_cert),
        (Part::CertsKnown, record.certs_known.then(Bytes::new)),
        (Part::PayloadInfo, record.payload_info),
    ]
    .into_iter()
    .filter_map(|(part, data)| Some((part, data?)))
    .collect();
    Record {
        height: BlockNumber::new(record.height),
        item: record.item,
        parts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(parts: &[Part]) -> Record {
        Record {
            height: BlockNumber::new(7),
            item: Bytes::from_static(b"item"),
            parts: parts
                .iter()
                .map(|&part| {
                    let data = match part {
                        Part::CertsKnown => Bytes::new(),
                        _ => Bytes::from(format!("{part:?}")),
                    };
                    (part, data)
                })
                .collect(),
        }
    }

    /// A record comes back as it was sent, its parts in [`Part`] order.
    #[test]
    fn a_record_is_received_as_sent() {
        let all = [
            Part::VidCommon,
            Part::Cert2,
            Part::StateCert,
            Part::CertsKnown,
            Part::PayloadInfo,
        ];
        for parts in [&all[..], &[], &[Part::Cert2, Part::PayloadInfo]] {
            let sent = record(parts);
            assert_eq!(from_proto(to_proto(sent.clone(), false)), sent);
        }
        let received = from_proto(to_proto(record(&[Part::PayloadInfo, Part::Cert2]), false));
        assert_eq!(received, record(&[Part::Cert2, Part::PayloadInfo]));
    }

    /// The index marker is never sent.
    #[test]
    fn the_index_is_left_out() {
        let sent = to_proto(record(&[Part::Cert2, Part::Index]), false);
        assert_eq!(from_proto(sent), record(&[Part::Cert2]));
    }

    /// Skipping the VID common data leaves out only it.
    #[test]
    fn skipping_vid_common_leaves_out_only_it() {
        let sent = to_proto(record(&[Part::VidCommon, Part::Cert2]), true);
        assert_eq!(from_proto(sent), record(&[Part::Cert2]));
    }
}
