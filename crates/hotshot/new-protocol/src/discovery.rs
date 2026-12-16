//! Records that make the API services of the validators findable.
//!
//! At the start of each epoch, a node with an API service signs a record for that epoch with
//! the service's URL and sends it to every consensus node. A node keeps, per epoch, the newest
//! record of each validator staked in that epoch, as long as nodes keep the epoch's stake
//! table (see [`RECENT_STAKE_TABLES_LIMIT`]), and hands each one it keeps to its storage writer. A client checks each signature against
//! the stake table of the record's epoch, so it need not trust whoever lists the records.

use std::collections::BTreeMap;

use consensus_api::discovery::SignedServiceRecord;
#[cfg(doc)]
use hotshot_types::constants::RECENT_STAKE_TABLES_LIMIT;
use hotshot_types::{data::EpochNumber, traits::node_implementation::NodeType};

/// Per epoch, the newest record of each validator.
#[derive(Debug)]
pub struct ServiceBook<T: NodeType> {
    epochs: BTreeMap<EpochNumber, BTreeMap<T::SignatureKey, SignedServiceRecord<T>>>,
}

impl<T: NodeType> ServiceBook<T> {
    /// The book of the valid ones of `records`.
    pub fn new(records: impl IntoIterator<Item = SignedServiceRecord<T>>) -> Self {
        let mut book = Self {
            epochs: BTreeMap::new(),
        };
        for record in records {
            if let Ok(verified) = record.verify() {
                book.insert(verified.epoch, record);
            }
        }
        book
    }

    /// Keeps `record` of `epoch` unless the one held for its signer in the epoch replaces it,
    /// and says whether it did.
    ///
    /// `record` must be verified and of `epoch`; whether its signer is staked in the epoch is
    /// the caller's to check.
    pub fn insert(&mut self, epoch: EpochNumber, record: SignedServiceRecord<T>) -> bool {
        let records = self.epochs.entry(epoch).or_default();
        if records
            .get(&record.signer)
            .is_some_and(|held| !record.replaces(held).unwrap_or(false))
        {
            return false;
        }
        records.insert(record.signer.clone(), record);
        true
    }

    /// The records of `epoch`.
    #[cfg(test)]
    pub(crate) fn records(
        &self,
        epoch: EpochNumber,
    ) -> impl Iterator<Item = &SignedServiceRecord<T>> {
        self.epochs
            .get(&epoch)
            .into_iter()
            .flat_map(BTreeMap::values)
    }

    /// Forgets the records of the epochs before `epoch`.
    pub fn drop_before(&mut self, epoch: EpochNumber) {
        self.epochs = self.epochs.split_off(&epoch);
    }
}

#[cfg(test)]
mod tests {
    use consensus_api::discovery::{ServiceRecord, signing_bytes};
    use hotshot_example_types::node_types::TestTypes;
    use hotshot_types::{signature_key::BLSPubKey, traits::signature_key::SignatureKey};

    use super::*;

    fn signed(index: u64, epoch: u64, sequence: u64) -> SignedServiceRecord<TestTypes> {
        let (public, private) = BLSPubKey::generated_from_seed_indexed([0; 32], index);
        let record = ServiceRecord {
            epoch: EpochNumber::new(epoch),
            api_url: format!("https://node-{index}.example/{sequence}")
                .parse()
                .unwrap(),
            sequence,
            api_key: None,
        }
        .encode();
        let signature =
            BLSPubKey::sign(&private, &signing_bytes(&record), public.scheme()).unwrap();
        SignedServiceRecord {
            record,
            signer: public,
            signature,
        }
    }

    fn insert(book: &mut ServiceBook<TestTypes>, record: SignedServiceRecord<TestTypes>) -> bool {
        let epoch = record.verify().unwrap().epoch;
        book.insert(epoch, record)
    }

    #[test]
    fn keeps_the_newest_record_per_validator_and_epoch() {
        let mut book = ServiceBook::new([]);
        assert!(insert(&mut book, signed(0, 1, 2)));
        assert!(!insert(&mut book, signed(0, 1, 1)), "an older record");
        assert!(!insert(&mut book, signed(0, 1, 2)), "the same record");
        assert!(insert(&mut book, signed(0, 1, 3)));
        assert!(insert(&mut book, signed(1, 1, 1)), "another validator");
        assert!(insert(&mut book, signed(0, 2, 1)), "another epoch");
    }

    #[test]
    fn forgets_records_of_dropped_epochs() {
        let mut book = ServiceBook::new([signed(0, 1, 5), signed(0, 2, 5)]);
        book.drop_before(EpochNumber::new(2));
        assert!(insert(&mut book, signed(0, 1, 1)), "epoch 1 was dropped");
        assert!(!insert(&mut book, signed(0, 2, 1)), "epoch 2 was kept");
    }

    #[test]
    fn restores_only_valid_records() {
        let mut forged = signed(0, 1, 5);
        forged.signer = BLSPubKey::generated_from_seed_indexed([0; 32], 1).0;
        let mut book = ServiceBook::new([forged]);
        assert!(insert(&mut book, signed(1, 1, 1)));
    }
}
