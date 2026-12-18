//! Requests named by an SLH-DSA key carry no signature.
//!
//! An SLH-DSA signature is 17,088 bytes. The transport authenticates a request's source, and a
//! responder answers a request only when the key it names is one of the source's keys, so a
//! request named by an SLH-DSA key carries the placeholder signature instead. A request named by
//! a BLS key is still signed, and a placeholder never stands in for a BLS signature.

use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use hotshot_types::{
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::{ConsensusPrivKey, ConsensusSignature},
    ed448::Ed448PrivKey,
    signature_key::BLSPubKey,
    slh_dsa::SlhDsaPrivKey,
    traits::signature_key::{SchemeId, SignatureKey},
};
use request_response::{
    RequestResponse, RequestResponseConfig, Serializable,
    data_source::DataSource,
    message::{Message, RequestMessage, ResponseMessage},
    network::{Bytes, Received, Sender},
    recipient_source::RecipientSource,
    request::Request,
};
use tokio::{sync::mpsc, time::timeout};

type Key = ConsensusPubKey;

/// Far below the 17,088 bytes of an SLH-DSA signature alone.
const SMALL_REQUEST_BYTES: usize = 1024;
/// The time to live a responder gives requests in these tests.
const TTL: Duration = Duration::from_secs(40);
/// How long a test waits for something to happen.
const ARRIVAL: Duration = Duration::from_secs(10);

// Signing.

#[test]
fn a_request_named_by_an_slh_dsa_key_carries_the_placeholder() {
    let node = participant(1);

    let request = RequestMessage::new_signed(&node.slh_dsa, &node.private_key, &content("wanted"))
        .expect("the request should be made");

    assert_eq!(request.public_key, node.slh_dsa);
    assert_eq!(request.signature, ConsensusSignature::Placeholder);
}

/// Without an SLH-DSA signature the request stays small on the wire.
#[test]
fn a_request_named_by_an_slh_dsa_key_is_small_on_the_wire() {
    let node = participant(1);

    let request = RequestMessage::new_signed(&node.slh_dsa, &node.private_key, &content("wanted"))
        .expect("the request should be made");
    let bytes = Message::Request(request)
        .to_bytes()
        .expect("the request should serialize");

    assert!(
        bytes.len() < SMALL_REQUEST_BYTES,
        "the request takes {} bytes",
        bytes.len()
    );
}

// Validation against the source's keys.

#[test]
fn validate_from_accepts_a_placeholder_request_named_by_an_slh_dsa_key_its_source_holds() {
    let node = participant(1);
    let request = unsigned(&node.slh_dsa, "wanted");

    for source_keys in [vec![node.slh_dsa], vec![node.bls, node.slh_dsa]] {
        let result = request.validate_from(TTL, &source_keys);
        assert!(result.is_ok(), "source keys {source_keys:?}: {result:?}");
    }
}

/// Also when the source holds the requester's other key, or no key at all.
#[test]
fn validate_from_rejects_a_request_whose_key_its_source_does_not_hold() {
    let [node, other] = [1, 2].map(participant);
    let unsigned_request = unsigned(&node.slh_dsa, "wanted");
    let signed_request = signed(&node.bls, &node.private_key, "wanted", now());

    for (request, source_keys) in [
        (&unsigned_request, vec![node.bls]),
        (&unsigned_request, vec![other.bls, other.slh_dsa]),
        (&unsigned_request, vec![]),
        (&signed_request, vec![node.slh_dsa]),
        (&signed_request, vec![other.bls, other.slh_dsa]),
    ] {
        let result = request.validate_from(TTL, &source_keys);
        assert!(
            result.is_err(),
            "request of {}, source keys {source_keys:?}",
            request.public_key
        );
    }
}

/// The placeholder never stands in for a BLS signature.
#[test]
fn validate_from_rejects_a_placeholder_request_named_by_a_bls_key() {
    let node = participant(1);
    let request = unsigned(&node.bls, "wanted");

    for source_keys in [vec![node.bls], vec![node.bls, node.slh_dsa]] {
        let result = request.validate_from(TTL, &source_keys);
        assert!(result.is_err(), "source keys {source_keys:?}");
    }
}

#[test]
fn validate_from_accepts_a_valid_signature_of_either_key_form_its_source_holds() {
    let node = participant(1);
    let bls_signed = RequestMessage::new_signed(&node.bls, &node.private_key, &content("wanted"))
        .expect("the request should be signed");
    assert!(
        matches!(bls_signed.signature, ConsensusSignature::Bls(_)),
        "setup: a request named by a BLS key is BLS-signed"
    );
    let slh_dsa_signed = signed(&node.slh_dsa, &node.private_key, "wanted", now());
    assert!(
        matches!(slh_dsa_signed.signature, ConsensusSignature::SlhDsa(_)),
        "setup: a request signed with SLH-DSA"
    );

    for request in [&bls_signed, &slh_dsa_signed] {
        let result = request.validate_from(TTL, &[node.bls, node.slh_dsa]);
        assert!(
            result.is_ok(),
            "request of {}: {result:?}",
            request.public_key
        );
    }
}

/// A signature over other content, or by another key, is rejected for either key form.
#[test]
fn validate_from_rejects_an_invalid_signature_of_either_key_form() {
    let [node, other] = [1, 2].map(participant);
    let mut requests = Vec::new();
    for key in [node.bls, node.slh_dsa] {
        let mut altered = signed(&key, &node.private_key, "wanted", now());
        altered.request = content("altered");
        requests.push(altered);

        let mut by_another_key = signed(&key, &node.private_key, "wanted", now());
        let other_key = if key == node.bls {
            other.bls
        } else {
            other.slh_dsa
        };
        by_another_key.signature = signed(&other_key, &other.private_key, "wanted", now())
            .signature
            .clone();
        requests.push(by_another_key);
    }

    for request in &requests {
        let result = request.validate_from(TTL, &[node.bls, node.slh_dsa]);
        assert!(
            result.is_err(),
            "request of {} for {:?}",
            request.public_key,
            request.request
        );
    }
}

/// A request older than the time to live is rejected, also one that carries the placeholder.
#[test]
fn validate_from_rejects_an_expired_request_also_with_the_placeholder() {
    let node = participant(1);
    let long_ago = now() - 1000;
    let mut unsigned_request = unsigned(&node.slh_dsa, "wanted");
    unsigned_request.timestamp_unix_seconds = long_ago;
    let signed_request = signed(&node.bls, &node.private_key, "wanted", long_ago);

    for request in [&unsigned_request, &signed_request] {
        let source_keys = [node.bls, node.slh_dsa];
        assert!(
            request
                .validate_from(Duration::from_secs(5000), &source_keys)
                .is_ok(),
            "setup: the request of {} is valid within a longer time to live",
            request.public_key
        );

        let result = request.validate_from(TTL, &source_keys);
        assert!(result.is_err(), "request of {}", request.public_key);
    }
}

/// The request's own validation runs, also for a request that carries the placeholder.
#[test]
fn validate_from_runs_the_requests_own_validation() {
    let node = participant(1);
    let unsigned_request = unsigned(&node.slh_dsa, INVALID_CONTENT);
    let signed_request = signed(&node.bls, &node.private_key, INVALID_CONTENT, now());

    for request in [&unsigned_request, &signed_request] {
        let result = request.validate_from(TTL, &[node.bls, node.slh_dsa]);
        assert!(result.is_err(), "request of {}", request.public_key);
    }
}

/// Only `validate_from`, which knows the source's keys, accepts the placeholder.
#[test]
fn validate_rejects_a_placeholder_request_of_either_key_form() {
    let node = participant(1);

    for key in [node.bls, node.slh_dsa] {
        let result = unsigned(&key, "wanted").validate(TTL);
        assert!(result.is_err(), "request of {key}");
    }
}

// The responder.

#[tokio::test]
async fn a_placeholder_request_from_a_source_holding_its_slh_dsa_key_is_answered() {
    let requester = participant(1);
    let mut node = Node::new();
    let request = unsigned(&requester.slh_dsa, "wanted");

    node.deliver(&request, vec![requester.bls, requester.slh_dsa])
        .await;

    let (recipient, response) = node.next_response().await;
    assert_eq!(
        (recipient, response.response),
        (requester.slh_dsa, answer_to(&request.request))
    );
}

/// The request is replayed by a source that holds other keys, or only the requester's BLS key;
/// then another node sends its own request, which is answered.
#[tokio::test]
async fn a_placeholder_request_from_a_source_without_its_key_is_not_answered() {
    let [requester, replayer, marker_sender] = [1, 2, 3].map(participant);
    let mut node = Node::new();
    let replayed = unsigned(&requester.slh_dsa, "replayed");
    let marker = unsigned(&marker_sender.slh_dsa, "marker");

    node.deliver(&replayed, vec![replayer.bls, replayer.slh_dsa])
        .await;
    node.deliver(&replayed, vec![requester.bls]).await;
    node.deliver(&marker, vec![marker_sender.bls, marker_sender.slh_dsa])
        .await;

    node.assert_only_the_marker_is_answered(&marker, marker_sender.slh_dsa)
        .await;
}

#[tokio::test]
async fn a_placeholder_request_named_by_a_bls_key_is_not_answered() {
    let [requester, marker_sender] = [1, 3].map(participant);
    let mut node = Node::new();
    let request = unsigned(&requester.bls, "unsigned");
    let marker = unsigned(&marker_sender.slh_dsa, "marker");

    node.deliver(&request, vec![requester.bls, requester.slh_dsa])
        .await;
    node.deliver(&marker, vec![marker_sender.bls, marker_sender.slh_dsa])
        .await;

    node.assert_only_the_marker_is_answered(&marker, marker_sender.slh_dsa)
        .await;
}

// Helpers.

/// Content whose own validation fails.
const INVALID_CONTENT: &str = "invalid content";

/// A node's keys of both forms, and its private key, which holds the secrets of both.
struct Participant {
    bls: Key,
    slh_dsa: Key,
    private_key: ConsensusPrivKey,
}

/// The participant with index `i`.
fn participant(i: u8) -> Participant {
    let (_, bls_only) = BLSPubKey::generated_from_seed_indexed([4; 32], u64::from(i));
    let slh_dsa = SlhDsaPrivKey::from_seed(&[i + 1; 48]).expect("a seed of the right length");
    let ed448 = Ed448PrivKey::try_from([i + 1; Ed448PrivKey::LEN].as_slice())
        .expect("57 bytes are an Ed448 secret");
    let private_key =
        ConsensusPrivKey::new(bls_only.bls().clone(), Some(slh_dsa)).with_ed448(Some(ed448));
    Participant {
        bls: Key::from_private_for(&private_key, SchemeId::Bls).unwrap(),
        slh_dsa: Key::from_private_for(&private_key, SchemeId::SlhDsa).unwrap(),
        private_key,
    }
}

fn content(text: &str) -> TestRequest {
    TestRequest(text.to_string())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time went backwards")
        .as_secs()
}

/// A request for `text` named by `key`, made now, that carries the placeholder.
fn unsigned(key: &Key, text: &str) -> RequestMessage<TestRequest, Key> {
    RequestMessage {
        public_key: *key,
        signature: ConsensusSignature::Placeholder,
        timestamp_unix_seconds: now(),
        request: content(text),
    }
}

/// A request for `text` named by `key`, made at `timestamp`, signed with the secret of the key's
/// scheme over the bytes a request signature covers: the request, the timestamp and the
/// protocol's namespace.
fn signed(
    key: &Key,
    private_key: &ConsensusPrivKey,
    text: &str,
    timestamp: u64,
) -> RequestMessage<TestRequest, Key> {
    let request = content(text);
    let signed_bytes = [
        request.to_bytes().unwrap().as_slice(),
        timestamp.to_le_bytes().as_slice(),
        b"espresso-request-response",
    ]
    .concat();
    let signature = Key::sign(private_key, &signed_bytes, key.scheme()).expect("the key signs");
    RequestMessage {
        public_key: *key,
        signature,
        timestamp_unix_seconds: timestamp,
        request,
    }
}

fn config() -> RequestResponseConfig {
    RequestResponseConfig {
        incoming_request_ttl: TTL,
        incoming_request_timeout: TTL,
        request_batch_size: 10,
        request_batch_interval: Duration::from_millis(100),
        max_incoming_requests: 10,
        max_incoming_requests_per_key: 10,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TestRequest(String);

impl Serializable for TestRequest {
    fn to_bytes(&self) -> Result<Vec<u8>> {
        Ok(self.0.as_bytes().to_vec())
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self> {
        Ok(Self(String::from_utf8(bytes.to_vec())?))
    }
}

impl Request for TestRequest {
    type Response = TestResponse;

    fn validate(&self) -> Result<()> {
        if self.0 == INVALID_CONTENT {
            bail!("the request is invalid");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TestResponse(String);

impl Serializable for TestResponse {
    fn to_bytes(&self) -> Result<Vec<u8>> {
        Ok(self.0.as_bytes().to_vec())
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self> {
        Ok(Self(String::from_utf8(bytes.to_vec())?))
    }
}

/// The answer the data source gives to `request`.
fn answer_to(request: &TestRequest) -> TestResponse {
    TestResponse(format!("answer to {}", request.0))
}

/// A sender that records each message with its recipient.
#[derive(Clone)]
struct RecordingSender(mpsc::UnboundedSender<(Key, Bytes)>);

#[async_trait]
impl Sender<Key> for RecordingSender {
    async fn send_direct_message(&self, message: &Bytes, recipient: Key) -> Result<()> {
        self.0
            .send((recipient, Arc::clone(message)))
            .map_err(|_| anyhow!("the test has ended"))
    }
}

/// A node that sends no requests.
struct NoRecipients;

#[async_trait]
impl RecipientSource<TestRequest, Key> for NoRecipients {
    async fn get_expected_responders(&self, _request: &TestRequest) -> Result<Vec<Key>> {
        Ok(Vec::new())
    }
}

/// A data source that records each request it is asked about, and answers it.
#[derive(Clone)]
struct RecordingDataSource(mpsc::UnboundedSender<TestRequest>);

#[async_trait]
impl DataSource<TestRequest> for RecordingDataSource {
    async fn derive_response_for(&self, request: &TestRequest) -> Result<TestResponse> {
        let _ = self.0.send(request.clone());
        Ok(answer_to(request))
    }
}

type Protocol = RequestResponse<
    RecordingSender,
    mpsc::Receiver<Received<Key>>,
    TestRequest,
    NoRecipients,
    RecordingDataSource,
    Key,
>;

/// A node running the protocol, with the inbox the network delivers to, and logs of what it
/// sends and of what its data source is asked.
struct Node {
    _protocol: Protocol,
    inbox: mpsc::Sender<Received<Key>>,
    sent: mpsc::UnboundedReceiver<(Key, Bytes)>,
    asked: mpsc::UnboundedReceiver<TestRequest>,
}

impl Node {
    fn new() -> Self {
        let (inbox, receiver) = mpsc::channel(100);
        let (sent_tx, sent) = mpsc::unbounded_channel();
        let (asked_tx, asked) = mpsc::unbounded_channel();
        let protocol = RequestResponse::new(
            config(),
            RecordingSender(sent_tx),
            receiver,
            NoRecipients,
            RecordingDataSource(asked_tx),
        );
        Self {
            _protocol: protocol,
            inbox,
            sent,
            asked,
        }
    }

    /// The network delivers `request` from a transport source to which the node's peer map binds
    /// `source_keys`.
    async fn deliver(&self, request: &RequestMessage<TestRequest, Key>, source_keys: Vec<Key>) {
        let message = Message::<TestRequest, Key>::Request(request.clone());
        let bytes = Arc::new(message.to_bytes().expect("the message should serialize"));
        self.inbox
            .send(Received { source_keys, bytes })
            .await
            .expect("the node should be running");
    }

    /// The next request the data source is asked about.
    async fn next_asked(&mut self) -> TestRequest {
        timeout(ARRIVAL, self.asked.recv())
            .await
            .expect("the data source should be asked")
            .expect("the node should be running")
    }

    /// The next response the node sends, and its recipient.
    async fn next_response(&mut self) -> (Key, ResponseMessage<TestRequest>) {
        let (recipient, bytes) = timeout(ARRIVAL, self.sent.recv())
            .await
            .expect("the node should send a response")
            .expect("the node should be running");
        match Message::<TestRequest, Key>::from_bytes(&bytes)
            .expect("the node should send a valid message")
        {
            Message::Response(response) => (recipient, response),
            Message::Request(request) => panic!("the node sends a request: {request:?}"),
        }
    }

    /// The data source is asked about `marker` first and about nothing else, and the node answers
    /// only `marker`, to `recipient`. Every request delivered before the marker was handled
    /// before it.
    async fn assert_only_the_marker_is_answered(
        &mut self,
        marker: &RequestMessage<TestRequest, Key>,
        recipient: Key,
    ) {
        assert_eq!(
            self.next_asked().await,
            marker.request,
            "the data source is asked about a request before the marker"
        );
        let (to, response) = self.next_response().await;
        assert_eq!(
            (to, response.response),
            (recipient, answer_to(&marker.request))
        );
        assert!(
            self.asked.try_recv().is_err(),
            "the data source is asked about another request"
        );
        assert!(
            self.sent.try_recv().is_err(),
            "the node sends more than the answer to the marker"
        );
    }
}
