use bytes::Bytes;
use consensus_api::discovery::{ServiceRecord, SignedServiceRecord, signing_bytes};
use hotshot_example_types::node_types::TestTypes;
use hotshot_types::{
    constants::RECENT_STAKE_TABLES_LIMIT,
    data::{EpochNumber, ViewNumber},
    signature_key::BLSPubKey,
    traits::signature_key::SignatureKey,
};

use crate::{
    consensus::ConsensusOutput,
    message::{Message, MessageType, Validated},
    tests::common::harness::TestHarness,
};

fn record(epoch: EpochNumber, sequence: u64) -> ServiceRecord {
    ServiceRecord {
        epoch,
        api_url: format!("https://api.example/{sequence}").parse().unwrap(),
        sequence,
        api_key: None,
    }
}

fn signed_by(index: u64, record: &ServiceRecord) -> SignedServiceRecord<TestTypes> {
    let (public, private) = BLSPubKey::generated_from_seed_indexed([0; 32], index);
    let record = record.encode();
    let signature = BLSPubKey::sign(&private, &signing_bytes(&record), public.scheme()).unwrap();
    SignedServiceRecord {
        record,
        signer: public,
        signature,
    }
}

fn message(record: &SignedServiceRecord<TestTypes>) -> Message<TestTypes, Validated> {
    Message {
        sender: record.signer,
        message_type: MessageType::ServiceRecord(record.encode()),
    }
}

/// Service records are appended to the message enum, so the variants earlier nodes decode keep
/// their tags, and carry the record as a length and its bytes.
#[test]
fn service_record_has_the_next_tag() {
    let message = MessageType::<TestTypes, Validated>::ServiceRecord(Bytes::from_static(&[7]));
    let bytes = bincode::serialize(&message).unwrap();
    let expected = [&5u32.to_le_bytes()[..], &1u64.to_le_bytes(), &[7]].concat();
    assert_eq!(
        bytes, expected,
        "the tag, then the record's length and bytes"
    );
}

/// A node keeps the newest valid record of a validator staked in a near epoch, and nothing else.
#[tokio::test]
async fn keeps_records_of_staked_validators() {
    let mut node = TestHarness::new(0).await;
    let epoch = node.coordinator().consensus().current_epoch();
    let kept = |node: &TestHarness| -> Vec<SignedServiceRecord<TestTypes>> {
        node.coordinator()
            .service_records(epoch)
            .into_iter()
            .cloned()
            .collect()
    };

    let newer = signed_by(1, &record(epoch, 2));
    node.message(message(&newer));
    node.message(message(&signed_by(1, &record(epoch, 1))));
    assert_eq!(
        kept(&node),
        std::slice::from_ref(&newer),
        "an older record is not kept"
    );

    node.message(message(&signed_by(1_000, &record(epoch, 3))));
    let mut forged = signed_by(2, &record(epoch, 3));
    forged.signer = BLSPubKey::generated_from_seed_indexed([0; 32], 3).0;
    node.message(message(&forged));
    node.message(Message::<TestTypes, Validated> {
        sender: newer.signer,
        message_type: MessageType::ServiceRecord(Bytes::from_static(&[1, 2, 3])),
    });
    assert_eq!(kept(&node), [newer], "unstaked, forged and undecodable");

    let far = epoch + 100;
    node.message(message(&signed_by(1, &record(far, 1))));
    assert!(
        node.coordinator().service_records(far).is_empty(),
        "a record of a far epoch is not kept"
    );
}

/// A node with a record signs it for each epoch it enters, keeps its own record, and forgets the
/// records of epochs whose stake tables are no longer kept.
#[tokio::test]
async fn signs_its_record_for_each_epoch() {
    let mut node = TestHarness::new(0).await;
    let key = node.connect_info().0;
    let template = record(EpochNumber::genesis(), 4);
    node.coordinator_mut().set_service_record(template.clone());

    for (view, epoch) in [(1, 1), (2, 1), (11, 2)] {
        let epoch = EpochNumber::new(epoch);
        node.coordinator_mut()
            .process_consensus_output(ConsensusOutput::ViewChanged(ViewNumber::new(view), epoch))
            .unwrap();
        let own = node.coordinator().service_records(epoch);
        let [own] = own.as_slice() else {
            panic!("one record of epoch {epoch}, got {}", own.len());
        };
        assert_eq!(own.signer, key);
        let verified = own.verify().unwrap();
        assert_eq!(
            verified,
            ServiceRecord {
                epoch,
                ..template.clone()
            }
        );
    }

    let latest = 2 + RECENT_STAKE_TABLES_LIMIT;
    node.coordinator_mut()
        .process_consensus_output(ConsensusOutput::ViewChanged(
            ViewNumber::new(10 * latest + 1),
            EpochNumber::new(latest),
        ))
        .unwrap();
    let kept = |epoch| {
        node.coordinator()
            .service_records(EpochNumber::new(epoch))
            .len()
    };
    assert_eq!((kept(1), kept(2), kept(latest)), (0, 1, 1));
}
