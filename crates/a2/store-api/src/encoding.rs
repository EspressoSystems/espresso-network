//! How the store encodes the items and parts of the chain.
//!
//! A [`Record`](crate::Record) carries them in this encoding, so that a receiver checks and stores
//! them as they are.

use bytes::Bytes;
use serde::{Serialize, de::DeserializeOwned};

/// The version of the encoding, its first byte.
///
/// A store refuses values of other versions.
pub const FORMAT: u8 = 1;

/// `value` as the store keeps it: [`FORMAT`], then its bincode encoding.
pub fn encode<T: Serialize>(value: &T) -> anyhow::Result<Bytes> {
    let mut bytes = vec![FORMAT];
    bincode::serialize_into(&mut bytes, value)?;
    Ok(bytes.into())
}

/// The value `bytes` encodes; an error if it is of another [`FORMAT`].
pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> anyhow::Result<T> {
    match bytes.split_first() {
        Some((&FORMAT, rest)) => Ok(bincode::deserialize(rest)?),
        Some((format, _)) => anyhow::bail!("a value of format {format}, this store reads {FORMAT}"),
        None => anyhow::bail!("an empty value"),
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use committable::Commitment;
    use espresso_types::{Leaf2, NamespaceId, NodeState, ValidatedState};
    use hotshot_types::simple_certificate::QuorumCertificate2;
    use versions::{NEW_PROTOCOL_VERSION, Upgrade};

    use super::*;
    use crate::{IndexRefusal, Item, PayloadIndex, PayloadInfo, Totals};

    /// The bytes the store keeps of a payload's info and index.
    ///
    /// Existing stores hold them, so they must not change.
    #[test]
    fn stored_encodings_do_not_change() {
        let info = PayloadInfo {
            blake3: [7; 32],
            size: 2,
            num_transactions: 3,
        };
        let expected = [
            &[FORMAT][..],
            &[7; 32],
            &2u64.to_le_bytes(),
            &3u64.to_le_bytes(),
        ];
        assert_eq!(encode(&info).unwrap()[..], expected.concat());

        let index = PayloadIndex {
            transactions: vec![Commitment::from_raw([3; 32])],
            namespaces: vec![(
                NamespaceId(9),
                Totals {
                    transactions: 1,
                    bytes: 4,
                },
            )],
            total: Totals {
                transactions: 1,
                bytes: 5,
            },
            refused: None,
            ranges: vec![Range { start: 6, end: 10 }],
        };
        let expected = [
            &[FORMAT][..],
            &1u64.to_le_bytes(),
            &[3; 32],
            &1u64.to_le_bytes(),
            &9u64.to_le_bytes(),
            &1u64.to_le_bytes(),
            &4u64.to_le_bytes(),
            &1u64.to_le_bytes(),
            &5u64.to_le_bytes(),
            &[0],
            &1u64.to_le_bytes(),
            &6u64.to_le_bytes(),
            &10u64.to_le_bytes(),
        ];
        assert_eq!(encode(&index).unwrap()[..], expected.concat());
        assert_eq!(decode::<PayloadIndex>(&expected.concat()).unwrap(), index);

        let refused = PayloadIndex {
            refused: Some(IndexRefusal::OverlappingTransactions),
            ..Default::default()
        };
        let expected = [
            &[FORMAT][..],
            &0u64.to_le_bytes(),
            &0u64.to_le_bytes(),
            &0u64.to_le_bytes(),
            &0u64.to_le_bytes(),
            &[1],
            &1u32.to_le_bytes(),
            &0u64.to_le_bytes(),
        ];
        assert_eq!(encode(&refused).unwrap()[..], expected.concat());
    }

    /// The bytes the store keeps of an item.
    ///
    /// Existing stores hold them, so they must not change, also when the types of the proposal or
    /// the certificate change. `data/item.bin` holds the genesis item. On a mismatch the test
    /// writes the bytes it got to `data/item-actual.bin`.
    #[tokio::test]
    async fn the_stored_item_does_not_change() {
        let item = stored(&genesis().await);
        let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("data");
        let expected = std::fs::read(data.join("item.bin")).unwrap_or_default();
        let actual = encode(&item).unwrap();
        if actual[..] != expected[..] {
            std::fs::write(data.join("item-actual.bin"), &actual).unwrap();
            panic!("the stored item changed; the new bytes are in data/item-actual.bin");
        }
        assert_eq!(decode::<Item>(&expected).unwrap(), item);
    }

    #[test]
    fn refuses_an_item_of_another_format() {
        assert!(decode::<Item>(&[FORMAT + 1, 0, 0]).is_err());
        assert!(decode::<Item>(&[]).is_err());
    }

    async fn genesis() -> Item {
        let instance = NodeState::mock().with_current_version(NEW_PROTOCOL_VERSION);
        let state = ValidatedState {
            chain_config: instance.chain_config.into(),
            ..Default::default()
        };
        let upgrade = Upgrade::trivial(NEW_PROTOCOL_VERSION);
        Item {
            proposal: Leaf2::genesis(&state, &instance, NEW_PROTOCOL_VERSION).await,
            cert1: QuorumCertificate2::genesis(&state, &instance, upgrade).await,
        }
    }

    /// `item` as the store keeps it, without the payload of its proposal.
    fn stored(item: &Item) -> Item {
        let mut proposal = item.proposal.clone();
        proposal.unfill_block_payload();
        Item {
            proposal,
            cert1: item.cert1.clone(),
        }
    }
}
