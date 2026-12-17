//! How a node takes the answer of a peer it asked for a certificate.
//!
//! A peer that holds a certificate the node lacks announces it once, and
//! serves it to the node once. The node asks it after the grace period and
//! waits [`FETCH_RETRY`] before it asks others too. These tests send the
//! hints and answers as the peer, and watch what reaches consensus.

use std::time::Duration;

use hotshot_example_types::node_types::TestTypes;
use hotshot_types::{signature_key::BLSPubKey, traits::signature_key::SignatureKey};
use tokio::time::timeout;

use super::common::{
    assertions::{any, is_cert2},
    harness::TestHarness,
    utils::TestData,
};
use crate::{
    cert_fetch::{FETCH_GRACE, FETCH_RETRY},
    message::{
        Message, MessageType, Validated,
        certificate::{CertificateFetchMessage, FetchedCertificate},
    },
};

/// The peer that announces the certificates, and is asked for them.
fn peer() -> BLSPubKey {
    BLSPubKey::generated_from_seed_indexed([0; 32], 1).0
}

fn from_peer(fetch: CertificateFetchMessage<TestTypes>) -> Message<TestTypes, Validated> {
    Message {
        sender: peer(),
        message_type: MessageType::CertificateFetch(fetch),
    }
}

/// An answer that comes after the peer's deadline still reaches consensus.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_answer_reaches_consensus() {
    let certified = TestData::new(1).await.views.swap_remove(0);
    let answer = FetchedCertificate::Certificate2(certified.cert2);
    let mut harness = TestHarness::new(0).await;

    harness.message(from_peer(CertificateFetchMessage::Hint(answer.id())));
    harness
        .process_for(FETCH_GRACE + FETCH_RETRY + FETCH_GRACE)
        .await;
    harness.message(from_peer(CertificateFetchMessage::Response(answer)));

    timeout(
        Duration::from_secs(10),
        harness.process_until(|inputs| any(inputs, is_cert2)),
    )
    .await
    .expect("the late answer reaches consensus");
}
