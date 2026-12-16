//! Catchup values of a type the reader does not know are refused.
//!
//! A writer that sends a later type sets a field of the `oneof` the reader does not have. The
//! reader skips the field, finds the `oneof` empty, and must refuse the value rather than misread
//! it.

use espresso_api::proto;
use prost::Message;

/// A message holding only field 2 of the `oneof`, a type of a later writer.
const LATER_TYPE: [u8; 3] = [0x12, 0x01, 0x00];

#[test]
fn refuses_a_leaf_of_an_unknown_type() {
    let response = proto::CatchupLeafChainResponse {
        leaves: vec![proto::CatchupLeaf::decode(&LATER_TYPE[..]).unwrap()],
        certificate: None,
    };
    let err = response.decode_leaves().unwrap_err();
    assert!(err.to_string().contains("no type"), "{err}");
}

#[test]
fn refuses_a_certificate2_of_an_unknown_type() {
    let response = proto::CatchupLeafChainResponse {
        leaves: vec![],
        certificate: Some(proto::CatchupCertificate2::decode(&LATER_TYPE[..]).unwrap()),
    };
    let err = response.decode_certificate().unwrap_err();
    assert!(err.to_string().contains("no type"), "{err}");
}

#[test]
fn refuses_a_state_certificate_of_an_unknown_type() {
    let response = proto::CatchupStateCertResponse::decode(&LATER_TYPE[..]).unwrap();
    let err = response.decode_certificate().unwrap_err();
    assert!(err.to_string().contains("no type"), "{err}");
}

#[test]
fn refuses_a_fee_tree_of_an_unknown_type() {
    let response = proto::FeeMerkleTreeResponse::decode(&LATER_TYPE[..]).unwrap();
    let err = response.decode_tree().unwrap_err();
    assert!(err.to_string().contains("no type"), "{err}");
}

#[test]
fn refuses_a_reward_tree_of_an_unknown_type() {
    let response = proto::RewardMerkleTreeV2Response::decode(&LATER_TYPE[..]).unwrap();
    let err = response.data().unwrap_err();
    assert!(err.to_string().contains("no type"), "{err}");
}
