//! A request names its own key, and the network gives the keys of the
//! request's transport source. A responder serves a request only when the
//! request's key is one of the source's keys, so a peer cannot replay another
//! node's signed request and use up that node's per-key allowance.

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use hotshot_types::{
    consensus_signature::ConsensusPrivKey, signature_key::BLSPubKey,
    traits::signature_key::SignatureKey,
};
use request_response::{
    RequestResponse, RequestResponseConfig, Serializable,
    data_source::DataSource,
    message::{Message, RequestMessage, ResponseMessage},
    network::{Bytes, Received, Sender},
    recipient_source::RecipientSource,
    request::Request,
};
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};

/// A peer that replays another node's signed request gets no response, and
/// the responder's data source is not asked.
///
/// The responder has room for one request at a time, and its data source
/// holds each request until the test lets it go. A replay that got through
/// would hold that room, and the request that follows would never reach the
/// data source.
#[tokio::test]
async fn a_replayed_request_gets_no_response_and_does_not_reach_the_data_source() {
    let [signer, replayer, other] = [1, 2, 3].map(key_pair);
    let mut node = Node::new(config(1, 1), Vec::new(), Gate::Closed);
    let replay = signed(&signer, "replayed");
    let marker = signed(&other, "marker");

    node.deliver(Message::Request(replay), vec![replayer.0])
        .await;
    node.deliver(Message::Request(marker.clone()), vec![other.0])
        .await;

    assert_eq!(
        node.next_asked().await,
        marker.request,
        "the data source is asked about the replay"
    );
    node.open_gate();
    let (recipient, response) = node.next_response().await;
    assert_eq!(
        (recipient, response.response),
        (other.0, answer_to(&marker.request))
    );
    assert!(
        node.asked.try_recv().is_err(),
        "the data source is asked about another request"
    );
    assert!(
        node.sent.try_recv().is_err(),
        "the node sends more than the answer to the marker"
    );
}

/// A replayed request does not use up the allowance of the key it names.
///
/// Each key may have one request in progress at a time, and the data source
/// holds each request until the test lets it go. Another peer replays a
/// request that the signer signed, then the signer sends its own request:
/// the signer's own request is served.
#[tokio::test]
async fn a_replayed_request_does_not_use_up_the_named_keys_allowance() {
    let [signer, replayer] = [1, 2].map(key_pair);
    let mut node = Node::new(config(10, 1), Vec::new(), Gate::Closed);
    let replay = signed(&signer, "replayed");
    let genuine = signed(&signer, "genuine");

    node.deliver(Message::Request(replay), vec![replayer.0])
        .await;
    node.deliver(Message::Request(genuine.clone()), vec![signer.0])
        .await;

    assert_eq!(
        node.next_asked().await,
        genuine.request,
        "the data source is asked about the replay, not about the signer's own request"
    );
    node.open_gate();
    let (recipient, response) = node.next_response().await;
    assert_eq!(
        (recipient, response.response),
        (signer.0, answer_to(&genuine.request))
    );
    assert!(
        node.asked.try_recv().is_err(),
        "the data source is asked about another request"
    );
}

/// A source may hold several keys, as a validator that rotated its signing
/// key does. A request that names any one of them is answered, to the key it
/// names.
#[tokio::test]
async fn a_request_naming_one_of_the_sources_keys_is_answered_to_that_key() {
    let [old, new] = [1, 2].map(key_pair);
    let mut node = Node::new(config(10, 2), Vec::new(), Gate::Open);
    let from_old = signed(&old, "from the old key");
    let from_new = signed(&new, "from the new key");

    node.deliver(Message::Request(from_old.clone()), vec![old.0, new.0])
        .await;
    node.deliver(Message::Request(from_new.clone()), vec![old.0, new.0])
        .await;

    let mut answers = BTreeSet::new();
    for _ in 0..2 {
        let (recipient, response) = node.next_response().await;
        answers.insert((recipient, response.response));
    }
    assert_eq!(
        answers,
        BTreeSet::from([
            (old.0, answer_to(&from_old.request)),
            (new.0, answer_to(&from_new.request)),
        ])
    );
}

/// A response reaches the request waiting for it whatever source keys it
/// arrives with: the requester's own validation judges it.
#[tokio::test]
async fn a_response_reaches_the_waiting_request_whatever_its_source_keys() {
    let [requester, responder, stranger] = [1, 2, 3].map(key_pair);
    let mut node = Node::new(config(10, 1), vec![responder.0], Gate::Open);
    let request = signed(&requester, "wanted");
    let waiting = tokio::spawn({
        let protocol = node.protocol.clone();
        let request = request.clone();
        async move {
            protocol
                .request(request, ARRIVAL, |_request, response| async move {
                    Ok(response)
                })
                .await
        }
    });
    // The node registers a request before it sends it.
    let (recipient, _) = timeout(ARRIVAL, node.sent.recv())
        .await
        .expect("the request should be sent")
        .expect("the node should be running");
    assert_eq!(
        recipient, responder.0,
        "setup: the request goes to the responder"
    );

    let answer = TestResponse("the answer".to_string());
    let response = ResponseMessage {
        request_hash: blake3::hash(&request.request.to_bytes().unwrap()),
        response: answer.clone(),
    };
    node.deliver(Message::Response(response), vec![stranger.0])
        .await;

    let received = timeout(ARRIVAL, waiting)
        .await
        .expect("the request should end")
        .expect("the request task should not panic")
        .expect("the request should be answered");
    assert_eq!(received, answer);
}

/// A source that holds two keys has one allowance for both. While a request
/// named by one key is in progress, a request named by the other key from the
/// same source gets no response and does not reach the data source.
///
/// Each source may have one request in progress at a time, and the data
/// source holds each request until the test lets it go. A marker request from
/// another source shows that the node has handled the second request.
#[tokio::test]
async fn a_request_naming_the_sources_other_key_shares_its_allowance() {
    let [first, second, other] = [1, 2, 3].map(key_pair);
    let mut node = Node::new(config(10, 1), Vec::new(), Gate::Closed);
    let source_keys = vec![first.0, second.0];
    let held = signed(&first, "held");
    let blocked = signed(&second, "blocked");
    let marker = signed(&other, "marker");

    node.deliver(Message::Request(held.clone()), source_keys.clone())
        .await;
    assert_eq!(
        node.next_asked().await,
        held.request,
        "setup: the data source holds the request named by the first key"
    );
    node.deliver(Message::Request(blocked), source_keys).await;
    node.deliver(Message::Request(marker.clone()), vec![other.0])
        .await;

    assert_eq!(
        node.next_asked().await,
        marker.request,
        "the data source is asked about the request named by the source's second key"
    );
    node.open_gate();
    let mut answers = BTreeSet::new();
    for _ in 0..2 {
        let (recipient, response) = node.next_response().await;
        answers.insert((recipient, response.response));
    }
    assert_eq!(
        answers,
        BTreeSet::from([
            (first.0, answer_to(&held.request)),
            (other.0, answer_to(&marker.request)),
        ])
    );
    assert!(
        node.asked.try_recv().is_err(),
        "the data source is asked about another request"
    );
    assert!(
        node.sent.try_recv().is_err(),
        "the node sends more than the answers to the held request and the marker"
    );
}

/// A source's allowance comes back when its request ends. After the request
/// named by the source's first key is answered, a request named by its second
/// key is served.
#[tokio::test]
async fn the_sources_allowance_comes_back_when_its_request_ends() {
    let [first, second] = [1, 2].map(key_pair);
    let mut node = Node::new(config(10, 1), Vec::new(), Gate::Closed);
    let source_keys = vec![first.0, second.0];
    let earlier = signed(&first, "earlier");
    let later = signed(&second, "later");

    node.deliver(Message::Request(earlier.clone()), source_keys.clone())
        .await;
    assert_eq!(
        node.next_asked().await,
        earlier.request,
        "setup: the data source holds the request named by the first key"
    );
    node.open_gate();
    let (recipient, response) = node.next_response().await;
    assert_eq!(
        (recipient, response.response),
        (first.0, answer_to(&earlier.request)),
        "setup: the request named by the first key is answered"
    );

    node.deliver(Message::Request(later.clone()), source_keys)
        .await;
    assert_eq!(node.next_asked().await, later.request);
    let (recipient, response) = node.next_response().await;
    assert_eq!(
        (recipient, response.response),
        (second.0, answer_to(&later.request))
    );
}

/// Each source has an allowance of its own. A request held for one source
/// does not stop the request of another source, which holds another key.
#[tokio::test]
async fn a_held_request_does_not_use_up_another_sources_allowance() {
    let [one, two] = [1, 2].map(key_pair);
    let mut node = Node::new(config(10, 1), Vec::new(), Gate::Closed);
    let from_one = signed(&one, "from source one");
    let from_two = signed(&two, "from source two");

    node.deliver(Message::Request(from_one.clone()), vec![one.0])
        .await;
    assert_eq!(
        node.next_asked().await,
        from_one.request,
        "setup: the data source holds the request of the first source"
    );
    node.deliver(Message::Request(from_two.clone()), vec![two.0])
        .await;
    assert_eq!(node.next_asked().await, from_two.request);

    node.open_gate();
    let mut answers = BTreeSet::new();
    for _ in 0..2 {
        let (recipient, response) = node.next_response().await;
        answers.insert((recipient, response.response));
    }
    assert_eq!(
        answers,
        BTreeSet::from([
            (one.0, answer_to(&from_one.request)),
            (two.0, answer_to(&from_two.request)),
        ])
    );
}

// Helpers.

/// How long a test waits for something to happen.
const ARRIVAL: Duration = Duration::from_secs(10);

/// The key pair of the participant with index `i`.
fn key_pair(i: u64) -> (BLSPubKey, ConsensusPrivKey) {
    BLSPubKey::generated_from_seed_indexed([4; 32], i)
}

/// A request for `content`, signed by `signer`.
fn signed(
    signer: &(BLSPubKey, ConsensusPrivKey),
    content: &str,
) -> RequestMessage<TestRequest, BLSPubKey> {
    RequestMessage::new_signed(&signer.0, &signer.1, &TestRequest(content.to_string()))
        .expect("the request should be signed")
}

/// A protocol configuration with room for `max_incoming_requests` requests in
/// progress, and for `max_incoming_requests_per_key` of each key.
fn config(
    max_incoming_requests: usize,
    max_incoming_requests_per_key: usize,
) -> RequestResponseConfig {
    RequestResponseConfig {
        incoming_request_ttl: Duration::from_secs(40),
        incoming_request_timeout: Duration::from_secs(40),
        request_batch_size: 10,
        request_batch_interval: Duration::from_millis(100),
        max_incoming_requests,
        max_incoming_requests_per_key,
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
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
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
struct RecordingSender(mpsc::UnboundedSender<(BLSPubKey, Bytes)>);

#[async_trait]
impl Sender<BLSPubKey> for RecordingSender {
    async fn send_direct_message(&self, message: &Bytes, recipient: BLSPubKey) -> Result<()> {
        self.0
            .send((recipient, Arc::clone(message)))
            .map_err(|_| anyhow!("the test has ended"))
    }
}

/// The fixed recipients of every request.
struct Recipients(Vec<BLSPubKey>);

#[async_trait]
impl RecipientSource<TestRequest, BLSPubKey> for Recipients {
    async fn get_expected_responders(&self, _request: &TestRequest) -> Result<Vec<BLSPubKey>> {
        Ok(self.0.clone())
    }
}

/// Whether a data source answers at once, or holds every request until the
/// test opens its gate.
#[derive(Clone, Copy)]
enum Gate {
    Open,
    Closed,
}

/// A data source that records each request it is asked about, and answers it
/// once its gate is open.
#[derive(Clone)]
struct GatedDataSource {
    asked: mpsc::UnboundedSender<TestRequest>,
    open: watch::Receiver<bool>,
}

#[async_trait]
impl DataSource<TestRequest> for GatedDataSource {
    async fn derive_response_for(&self, request: &TestRequest) -> Result<TestResponse> {
        let _ = self.asked.send(request.clone());
        let mut open = self.open.clone();
        open.wait_for(|open| *open)
            .await
            .map(|_| ())
            .context("the test has ended")?;
        Ok(answer_to(request))
    }
}

type Protocol = RequestResponse<
    RecordingSender,
    mpsc::Receiver<Received<BLSPubKey>>,
    TestRequest,
    Recipients,
    GatedDataSource,
    BLSPubKey,
>;

/// A node running the protocol, with the inbox the network delivers to, and
/// logs of what it sends and of what its data source is asked.
struct Node {
    protocol: Protocol,
    inbox: mpsc::Sender<Received<BLSPubKey>>,
    sent: mpsc::UnboundedReceiver<(BLSPubKey, Bytes)>,
    asked: mpsc::UnboundedReceiver<TestRequest>,
    gate: watch::Sender<bool>,
}

impl Node {
    /// A node that sends its requests to `recipients`.
    fn new(config: RequestResponseConfig, recipients: Vec<BLSPubKey>, gate: Gate) -> Self {
        let (inbox, receiver) = mpsc::channel(100);
        let (sent_tx, sent) = mpsc::unbounded_channel();
        let (asked_tx, asked) = mpsc::unbounded_channel();
        let (gate, open) = watch::channel(matches!(gate, Gate::Open));
        let protocol = RequestResponse::new(
            config,
            RecordingSender(sent_tx),
            receiver,
            Recipients(recipients),
            GatedDataSource {
                asked: asked_tx,
                open,
            },
        );
        Self {
            protocol,
            inbox,
            sent,
            asked,
            gate,
        }
    }

    /// The network delivers `message` from a transport source to which the
    /// node's peer map binds `source_keys`.
    async fn deliver(&self, message: Message<TestRequest, BLSPubKey>, source_keys: Vec<BLSPubKey>) {
        let bytes = Arc::new(message.to_bytes().expect("the message should serialize"));
        self.inbox
            .send(Received { source_keys, bytes })
            .await
            .expect("the node should be running");
    }

    /// Let the data source answer.
    fn open_gate(&self) {
        self.gate.send_replace(true);
    }

    /// The next request the data source is asked about.
    async fn next_asked(&mut self) -> TestRequest {
        timeout(ARRIVAL, self.asked.recv())
            .await
            .expect("the data source should be asked")
            .expect("the node should be running")
    }

    /// The next response the node sends, and its recipient.
    async fn next_response(&mut self) -> (BLSPubKey, ResponseMessage<TestRequest>) {
        let (recipient, bytes) = timeout(ARRIVAL, self.sent.recv())
            .await
            .expect("the node should send a response")
            .expect("the node should be running");
        match Message::<TestRequest, BLSPubKey>::from_bytes(&bytes)
            .expect("the node should send a valid message")
        {
            Message::Response(response) => (recipient, response),
            Message::Request(request) => panic!("the node sends a request: {request:?}"),
        }
    }
}
