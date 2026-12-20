//! A request that outlives a change of the node's key changes its name with it.
//!
//! `request_indefinitely` asks for the requester's key before every attempt, and names and signs
//! that attempt with the key it gets. A node that switches from its BLS key to its SLH-DSA key
//! while a request waits names the next attempt by its SLH-DSA key, which the responder's
//! transport now binds to it.

use std::{
    collections::HashMap,
    future::{Ready, ready},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Result, anyhow};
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
    RequestError, RequestResponse, RequestResponseConfig, Serializable,
    data_source::DataSource,
    message::{Message, RequestMessage},
    network::{Bytes, Received, Sender},
    recipient_source::RecipientSource,
    request::Request,
};
use tokio::{sync::mpsc, task::yield_now, time::timeout};

type Key = ConsensusPubKey;

/// How long an attempt waits for an answer in the test whose first attempt is never answered.
const SHORT_ATTEMPT: Duration = Duration::from_secs(1);
/// How long an attempt waits for an answer in the tests whose first attempt is answered or fails.
const LONG_ATTEMPT: Duration = Duration::from_secs(10);
/// How long a test waits for a request to end.
const REQUEST_END: Duration = Duration::from_secs(30);
/// The content every test requests.
const WANTED: &str = "wanted";

/// The key switches while the request waits. The first attempt is named by the BLS key, which
/// the responder's transport does not bind to the requester, so it is never answered. The next
/// attempt asks for the key again, is named by the SLH-DSA key, and is answered.
///
/// The key is asked for exactly twice: the first attempt always times out, and the second is
/// answered within milliseconds, far inside its one second.
#[tokio::test]
async fn the_attempt_after_a_timeout_is_named_by_the_key_of_that_moment() {
    let [requester, responder] = [1, 2].map(participant);
    let mut network = Network::new(
        &requester,
        &responder,
        vec![requester.slh_dsa],
        Recipients::These(vec![responder.bls]),
    );
    let keys = KeyOverTime::new(requester.bls, requester.slh_dsa);

    let result = network
        .request(&keys, &requester.private_key, SHORT_ATTEMPT)
        .await;

    assert_eq!(
        result.expect("the request should be answered"),
        answer_to(&content(WANTED))
    );
    assert_eq!(keys.calls(), 2, "the key is asked for once per attempt");
    let first = network.first_sent_request();
    assert_eq!(
        first.public_key, requester.bls,
        "the first attempt is named by the first key"
    );
    assert!(
        matches!(first.signature, ConsensusSignature::Bls(_)),
        "the first attempt, named by a BLS key, is BLS-signed: {:?}",
        first.signature
    );
}

/// A second call would give the SLH-DSA key, which the responder's transport does not bind to the
/// requester.
#[tokio::test]
async fn a_request_answered_on_its_first_attempt_asks_for_the_key_once() {
    let [requester, responder] = [1, 2].map(participant);
    let network = Network::new(
        &requester,
        &responder,
        vec![requester.bls],
        Recipients::These(vec![responder.bls]),
    );
    let keys = KeyOverTime::new(requester.bls, requester.slh_dsa);

    let result = network
        .request(&keys, &requester.private_key, LONG_ATTEMPT)
        .await;

    assert_eq!(
        result.expect("the request should be answered"),
        answer_to(&content(WANTED))
    );
    assert_eq!(keys.calls(), 1, "the key is asked for once per attempt");
}

/// The requester cannot find the responders. That error ends the request, with no other attempt.
#[tokio::test]
async fn an_attempt_that_fails_without_a_timeout_ends_the_request() {
    let [requester, responder] = [1, 2].map(participant);
    let network = Network::new(
        &requester,
        &responder,
        vec![requester.bls],
        Recipients::Unknown,
    );
    let keys = KeyOverTime::new(requester.bls, requester.slh_dsa);

    let result = network
        .request(&keys, &requester.private_key, LONG_ATTEMPT)
        .await;

    assert!(
        matches!(result, Err(RequestError::InvalidRequest(_))),
        "{result:?}"
    );
    assert_eq!(keys.calls(), 1, "the key is asked for once per attempt");
}

// Helpers.

/// The requester's key over time, as `request_indefinitely` asks for it: `first` on the first
/// call, `later` on every call after it.
struct KeyOverTime {
    first: Key,
    later: Key,
    calls: AtomicUsize,
}

impl KeyOverTime {
    fn new(first: Key, later: Key) -> Arc<Self> {
        Arc::new(Self {
            first,
            later,
            calls: AtomicUsize::new(0),
        })
    }

    /// The function that gives the key of the moment.
    fn current(self: &Arc<Self>) -> impl Fn() -> Ready<Key> + Send + Sync + use<> {
        let this = Arc::clone(self);
        move || {
            let key = if this.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                this.first
            } else {
                this.later
            };
            ready(key)
        }
    }

    /// How many times the key was asked for.
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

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
        slh_dsa: Key::from_private_for(&private_key, SchemeId::Hybrid).unwrap(),
        private_key,
    }
}

fn content(text: &str) -> TestRequest {
    TestRequest(text.to_string())
}

fn config() -> RequestResponseConfig {
    RequestResponseConfig {
        incoming_request_ttl: Duration::from_secs(40),
        incoming_request_timeout: Duration::from_secs(40),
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

/// One node's side of the network: it delivers each message to the inbox of the node that holds
/// the recipient's key, from a transport source to which that node binds `source_keys`, and logs
/// it.
#[derive(Clone)]
struct Link {
    routes: Arc<HashMap<Key, mpsc::Sender<Received<Key>>>>,
    source_keys: Vec<Key>,
    log: mpsc::UnboundedSender<Bytes>,
}

#[async_trait]
impl Sender<Key> for Link {
    async fn send_direct_message(&self, message: &Bytes, recipient: Key) -> Result<()> {
        self.log
            .send(Arc::clone(message))
            .map_err(|_| anyhow!("the test has ended"))?;
        let inbox = self
            .routes
            .get(&recipient)
            .ok_or_else(|| anyhow!("no node holds key {recipient}"))?;
        inbox
            .send(Received {
                source_keys: self.source_keys.clone(),
                bytes: Arc::clone(message),
            })
            .await
            .map_err(|_| anyhow!("the test has ended"))
    }
}

/// The responders a node sends its requests to.
enum Recipients {
    These(Vec<Key>),
    /// The node cannot find the responders.
    Unknown,
}

#[async_trait]
impl RecipientSource<TestRequest, Key> for Recipients {
    async fn get_expected_responders(&self, _request: &TestRequest) -> Result<Vec<Key>> {
        match self {
            Self::These(recipients) => Ok(recipients.clone()),
            Self::Unknown => {
                // As a lookup over the network does. Then a request that retried this error
                // forever would still let the test's timeout fire.
                yield_now().await;
                Err(anyhow!("the responders are unknown"))
            },
        }
    }
}

/// A data source that answers every request.
#[derive(Clone)]
struct Answering;

#[async_trait]
impl DataSource<TestRequest> for Answering {
    async fn derive_response_for(&self, request: &TestRequest) -> Result<TestResponse> {
        Ok(answer_to(request))
    }
}

type Protocol =
    RequestResponse<Link, mpsc::Receiver<Received<Key>>, TestRequest, Recipients, Answering, Key>;

/// A requester and a responder joined by a network, with a log of what the requester sends.
struct Network {
    requester: Protocol,
    _responder: Protocol,
    requester_sent: mpsc::UnboundedReceiver<Bytes>,
    _responder_sent: mpsc::UnboundedReceiver<Bytes>,
}

impl Network {
    /// The requester sends its requests to `recipients`. The responder's transport binds the
    /// requester's source to `requester_source_keys`.
    fn new(
        requester: &Participant,
        responder: &Participant,
        requester_source_keys: Vec<Key>,
        recipients: Recipients,
    ) -> Self {
        let (requester_inbox, requester_receiver) = mpsc::channel(100);
        let (responder_inbox, responder_receiver) = mpsc::channel(100);
        let (requester_log, requester_sent) = mpsc::unbounded_channel();
        let (responder_log, responder_sent) = mpsc::unbounded_channel();
        let to_responder = Link {
            routes: Arc::new(HashMap::from([
                (responder.bls, responder_inbox.clone()),
                (responder.slh_dsa, responder_inbox),
            ])),
            source_keys: requester_source_keys,
            log: requester_log,
        };
        let to_requester = Link {
            routes: Arc::new(HashMap::from([
                (requester.bls, requester_inbox.clone()),
                (requester.slh_dsa, requester_inbox),
            ])),
            source_keys: vec![responder.bls, responder.slh_dsa],
            log: responder_log,
        };
        Self {
            requester: RequestResponse::new(
                config(),
                to_responder,
                requester_receiver,
                recipients,
                Answering,
            ),
            _responder: RequestResponse::new(
                config(),
                to_requester,
                responder_receiver,
                Recipients::These(Vec::new()),
                Answering,
            ),
            requester_sent,
            _responder_sent: responder_sent,
        }
    }

    /// The requester requests `WANTED` until it is answered, with the key `keys` gives before
    /// each attempt, and `attempt` for each attempt to wait for an answer.
    async fn request(
        &self,
        keys: &Arc<KeyOverTime>,
        private_key: &ConsensusPrivKey,
        attempt: Duration,
    ) -> std::result::Result<TestResponse, RequestError> {
        let request = self.requester.request_indefinitely(
            keys.current(),
            private_key,
            attempt,
            content(WANTED),
            |_request, response| async move { Ok(response) },
        );
        timeout(REQUEST_END, request)
            .await
            .expect("the request should end")
    }

    /// The first request the requester sent.
    fn first_sent_request(&mut self) -> RequestMessage<TestRequest, Key> {
        let bytes = self
            .requester_sent
            .try_recv()
            .expect("the requester should have sent a request");
        match Message::<TestRequest, Key>::from_bytes(&bytes)
            .expect("the requester should send a valid message")
        {
            Message::Request(request) => request,
            Message::Response(response) => panic!("the requester sends a response: {response:?}"),
        }
    }
}
