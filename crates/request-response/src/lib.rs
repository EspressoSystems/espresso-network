//! This crate contains a general request-response protocol. It is used to send requests to
//! a set of recipients and wait for responses.

use std::{
    collections::HashMap,
    future::Future,
    marker::PhantomData,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use data_source::DataSource;
use derive_more::derive::Deref;
use hotshot_types::traits::signature_key::SignatureKey;
use message::{Message, MessageFrame, RequestMessage, ResponseMessage};
use network::{Bytes, Received, Receiver, Sender};
use parking_lot::RwLock;
use rand::seq::SliceRandom;
use recipient_source::RecipientSource;
use request::Request;
use tokio::{
    spawn,
    sync::mpsc,
    time::{sleep, timeout},
};
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, error, info, trace, warn};
use util::{BoundedVecDeque, NamedSemaphore, NamedSemaphoreError};

/// The data source trait. Is what we use to derive the response data for a request
pub mod data_source;
/// The message type. Is the base type for all messages in the request-response protocol
pub mod message;
/// The network traits. Is what we use to send and receive messages over the network as
/// the protocol
pub mod network;
/// The recipient source trait. Is what we use to get the recipients that a specific message should
/// expect responses from
pub mod recipient_source;
/// The request trait. Is what we use to define a request and a corresponding response type
pub mod request;
/// Utility types and functions
mod util;

/// A type alias for the hash of a request
pub type RequestHash = blake3::Hash;

/// The map of active outgoing requests: request hash → the waiters registered by concurrent
/// [`RequestResponseInner::request`] calls for the same data. Guarded by a synchronous lock so
/// waiters can deregister themselves in `Drop`; it is never held across an `await`
type ActiveRequestsMap = Arc<RwLock<HashMap<RequestHash, Vec<Waiter>>>>;

/// A type alias for the list of tasks that are responding to requests
pub type IncomingRequests<K> = NamedSemaphore<K>;

/// The number of serialized responses each waiter buffers before drops occur. Only one valid
/// response is needed and batched senders keep re-requesting, so extra responses are free to
/// drop. Kept small because bodies (leaves, merkle trees, VID shares) can be large and every
/// in-flight request pins its own buffer
const RESPONSE_BUFFER_SIZE: usize = 16;

/// The errors that can occur when making a request for data
#[derive(thiserror::Error, Debug)]
pub enum RequestError {
    /// The request timed out
    #[error("request timed out")]
    Timeout,
    /// The request was invalid
    #[error("request was invalid")]
    InvalidRequest(anyhow::Error),
    /// Other errors
    #[error("other error")]
    Other(anyhow::Error),
}

/// A trait for serializing and deserializing a type to and from a byte array. [`Request`] types and
/// [`Response`] types will need to implement this trait
pub trait Serializable: Sized {
    /// Serialize the type to a byte array. If this is for a [`Request`] and your [`Request`] type
    /// is represented as an enum, please make sure that you serialize it with a unique type ID. Otherwise,
    /// you may end up with collisions as the request hash is used as a unique identifier
    ///
    /// # Errors
    /// - If the type cannot be serialized to a byte array
    fn to_bytes(&self) -> Result<Vec<u8>>;

    /// Deserialize the type from a byte array
    ///
    /// # Errors
    /// - If the byte array is not a valid representation of the type
    fn from_bytes(bytes: &[u8]) -> Result<Self>;
}

/// The underlying configuration for the request-response protocol
#[derive(Clone)]
pub struct RequestResponseConfig {
    /// The timeout for incoming requests. Do not respond to a request after this threshold
    /// has passed.
    pub incoming_request_ttl: Duration,
    /// The maximum amount of time we will spend trying to both derive a response for a request and
    /// send the response over the wire.
    pub incoming_request_timeout: Duration,
    /// The batch size for outgoing requests. This is the number of request messages that we will
    /// send out at a time for a single request before waiting for the [`request_batch_interval`].
    pub request_batch_size: usize,
    /// The time to wait (per request) between sending out batches of request messages
    pub request_batch_interval: Duration,
    /// The maximum (global) number of incoming requests that can be processed at any given time.
    pub max_incoming_requests: usize,
    /// The maximum number of incoming requests that can be processed for a single key at any given time.
    pub max_incoming_requests_per_key: usize,
}

/// A protocol that allows for request-response communication. Is cheaply cloneable, so there is no
/// need to wrap it in an `Arc`
#[derive(Deref)]
pub struct RequestResponse<
    S: Sender<K>,
    R: Receiver<K>,
    Req: Request,
    RS: RecipientSource<Req, K>,
    DS: DataSource<Req>,
    K: SignatureKey + 'static,
> {
    #[deref]
    /// The inner implementation of the request-response protocol
    pub inner: Arc<RequestResponseInner<S, R, Req, RS, DS, K>>,
    /// A handle to the receiving task. This will automatically get cancelled when the protocol is dropped
    _receiving_task_handle: Arc<AbortOnDropHandle<()>>,
}

/// We need to manually implement the `Clone` trait for this type because deriving
/// `Deref` will cause an issue where it tries to clone the inner field instead
impl<
    S: Sender<K>,
    R: Receiver<K>,
    Req: Request,
    RS: RecipientSource<Req, K>,
    DS: DataSource<Req>,
    K: SignatureKey + 'static,
> Clone for RequestResponse<S, R, Req, RS, DS, K>
{
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            _receiving_task_handle: Arc::clone(&self._receiving_task_handle),
        }
    }
}

impl<
    S: Sender<K>,
    R: Receiver<K>,
    Req: Request,
    RS: RecipientSource<Req, K>,
    DS: DataSource<Req>,
    K: SignatureKey + 'static,
> RequestResponse<S, R, Req, RS, DS, K>
{
    /// Create a new [`RequestResponseProtocol`]
    pub fn new(
        // The configuration for the protocol
        config: RequestResponseConfig,
        // The network sender that [`RequestResponseProtocol`] will use to send messages
        sender: S,
        // The network receiver that [`RequestResponseProtocol`] will use to receive messages
        receiver: R,
        // The recipient source that [`RequestResponseProtocol`] will use to get the recipients
        // that a specific message should expect responses from
        recipient_source: RS,
        // The [response] data source that [`RequestResponseProtocol`] will use to derive the
        // response data for a specific request
        data_source: DS,
    ) -> Self {
        // Create the inner implementation
        let inner = Arc::new(RequestResponseInner {
            config,
            sender,
            recipient_source,
            data_source,
            active_requests: ActiveRequestsMap::default(),
            next_waiter_id: AtomicU64::new(0),
            phantom_data: PhantomData,
        });

        // Start the task that receives messages and handles them. This will automatically get cancelled
        // when the protocol is dropped
        let inner_clone = Arc::clone(&inner);
        let receive_task_handle =
            AbortOnDropHandle::new(tokio::spawn(inner_clone.receiving_task(receiver)));

        // Return the protocol
        Self {
            inner,
            _receiving_task_handle: Arc::new(receive_task_handle),
        }
    }
}

/// The inner implementation for the request-response protocol
pub struct RequestResponseInner<
    S: Sender<K>,
    R: Receiver<K>,
    Req: Request,
    RS: RecipientSource<Req, K>,
    DS: DataSource<Req>,
    K: SignatureKey + 'static,
> {
    /// The configuration of the protocol
    config: RequestResponseConfig,
    /// The sender to use for the protocol
    pub sender: S,
    /// The recipient source to use for the protocol
    pub recipient_source: RS,
    /// The data source to use for the protocol
    data_source: DS,
    /// The map of currently active, outgoing requests
    active_requests: ActiveRequestsMap,
    /// The id to assign to the next registered waiter
    next_waiter_id: AtomicU64,
    /// Phantom data to help with type inference
    phantom_data: PhantomData<(K, R, Req, DS)>,
}
impl<
    S: Sender<K>,
    R: Receiver<K>,
    Req: Request,
    RS: RecipientSource<Req, K>,
    DS: DataSource<Req>,
    K: SignatureKey + 'static,
> RequestResponseInner<S, R, Req, RS, DS, K>
{
    /// Request something from the protocol indefinitely until we get a response
    /// or there was a critical error (e.g. the request could not be signed).
    ///
    /// Each attempt is named by the key `public_key` gives at that moment, so a
    /// request that outlives a change of the node's key changes its name with it.
    ///
    /// # Errors
    /// - If the request was invalid
    /// - If there was a critical error (e.g. the channel was closed)
    pub async fn request_indefinitely<KF, KFut, F, Fut, O>(
        self: &Arc<Self>,
        // The key to name the next attempt by
        public_key: KF,
        private_key: &K::PrivateKey,
        // The estimated TTL of other participants. This is used to decide when to
        // stop making requests and sign a new one
        estimated_request_ttl: Duration,
        // The request to make
        request: Req,
        // The response validation function
        response_validation_fn: F,
    ) -> std::result::Result<O, RequestError>
    where
        KF: Fn() -> KFut + Send + Sync,
        KFut: Future<Output = K> + Send,
        F: Fn(&Req, Req::Response) -> Fut + Send + Sync + Clone,
        Fut: Future<Output = anyhow::Result<O>> + Send,
        O: Send,
    {
        loop {
            // Sign a request message, named by the key of this attempt
            let request_message = RequestMessage::new_signed(
                &public_key().await,
                private_key,
                &request,
            )
            .map_err(|e| {
                RequestError::InvalidRequest(anyhow::anyhow!("failed to sign request message: {e}"))
            })?;

            // Request the data, handling the errors appropriately
            match self
                .request(
                    request_message,
                    estimated_request_ttl,
                    response_validation_fn.clone(),
                )
                .await
            {
                Ok(response) => return Ok(response),
                Err(RequestError::Timeout) => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Request something from the protocol and wait for the first response that passes
    /// validation. Concurrent requests for the same data (determined by `Blake3` hash of the
    /// request) share incoming responses, but each caller validates them independently and all
    /// of them make requests until their own timeout is reached.
    ///
    /// # Errors
    /// - If the request times out
    /// - If the request we sign is invalid
    pub async fn request<F, Fut, O>(
        self: &Arc<Self>,
        request_message: RequestMessage<Req, K>,
        timeout_duration: Duration,
        response_validation_fn: F,
    ) -> std::result::Result<O, RequestError>
    where
        F: Fn(&Req, Req::Response) -> Fut + Send + Sync,
        Fut: Future<Output = anyhow::Result<O>> + Send,
        O: Send,
    {
        // The hash identifies the request on the wire and joins concurrent callers
        let request_hash = blake3::hash(&request_message.request.to_bytes().map_err(|e| {
            RequestError::InvalidRequest(anyhow::anyhow!(
                "failed to serialize request message: {e}"
            ))
        })?);

        // Register before sending so no response can be missed. Deregisters itself when
        // dropped, on success, timeout, and cancellation alike
        let mut response_receiver = self.register_waiter(request_hash);

        let message = Bytes::from(
            Message::Request(request_message.clone())
                .to_bytes()
                .map_err(|e| {
                    RequestError::InvalidRequest(anyhow::anyhow!(
                        "failed to serialize request message: {e}"
                    ))
                })?,
        );

        // The deadline covers sending too: looking up recipients and sending can both park
        timeout(timeout_duration, async {
            // The request is re-sent by a background task that is aborted when the handle drops
            // with this function
            let _batched_sending_task = self
                .spawn_batched_sender(request_message.clone(), message, timeout_duration)
                .await?;

            loop {
                let body = response_receiver.recv().await.ok_or_else(|| {
                    // Unreachable: the active-requests map holds a sender for as long as
                    // `response_receiver` is registered, and it deregisters only on drop
                    RequestError::Other(anyhow!("response channel closed"))
                })?;

                // Decoding here rather than in the receiving task keeps that task a pure
                // router: a flood of responses costs only the callers that asked for them,
                // bounded by their buffers
                let response = match Req::Response::from_bytes(&body) {
                    Ok(response) => response,
                    Err(e) => {
                        debug!("Received undecodable response: {e:#}");
                        continue;
                    },
                };

                match response_validation_fn(&request_message.request, response).await {
                    Ok(validated) => return Ok(validated),
                    Err(e) => debug!("Received invalid response: {e:#}"),
                }
            }
        })
        .await
        .map_err(|_| RequestError::Timeout)?
    }

    /// Register a waiter for responses to the request with the given hash
    fn register_waiter(self: &Arc<Self>, request_hash: RequestHash) -> ResponseReceiver {
        let (sender, receiver) = mpsc::channel(RESPONSE_BUFFER_SIZE);
        let id = self.next_waiter_id.fetch_add(1, Ordering::Relaxed);

        self.active_requests
            .write()
            .entry(request_hash)
            .or_default()
            .push(Waiter { id, sender });

        ResponseReceiver {
            request_hash,
            id,
            receiver,
            active_requests: Arc::clone(&self.active_requests),
        }
    }

    /// Spawn the task that repeatedly sends a batched request to
    /// [`config.request_batch_size`] recipients at a time until `timeout_duration` elapses
    /// or the returned handle is dropped
    async fn spawn_batched_sender(
        self: &Arc<Self>,
        request_message: RequestMessage<Req, K>,
        message: Bytes,
        timeout_duration: Duration,
    ) -> std::result::Result<AbortOnDropHandle<()>, RequestError> {
        // Shuffle so we don't always send to the same recipients in the same order
        let mut recipients = self
            .recipient_source
            .get_expected_responders(&request_message.request)
            .await
            .map_err(|e| {
                RequestError::InvalidRequest(anyhow::anyhow!(
                    "failed to get expected responders for request: {e}"
                ))
            })?;
        recipients.shuffle(&mut rand::thread_rng());

        let start_time = Instant::now();

        let self_clone = Arc::clone(self);
        Ok(AbortOnDropHandle::new(spawn(async move {
            // Without this the loop below would have no await point and spin until the deadline.
            // A single-validator network hits it, as the expected responders exclude ourselves
            if recipients.is_empty() {
                debug!("No recipients for request {request_message:?}");
                return;
            }

            // At most `request_batch_size` sends in flight at a time: pushing beyond the queue's
            // capacity evicts (and thereby aborts) the oldest send task
            let mut outgoing_requests = BoundedVecDeque::new(self_clone.config.request_batch_size);

            while start_time.elapsed() < timeout_duration {
                for recipient_batch in recipients.chunks(self_clone.config.request_batch_size) {
                    for recipient in recipient_batch {
                        let self_clone = Arc::clone(&self_clone);
                        let request_message_clone = request_message.clone();
                        let recipient_clone = recipient.clone();
                        let message_clone = Arc::clone(&message);

                        let individual_sending_task = spawn(async move {
                            trace!(
                                "Sending request {request_message_clone:?} to {recipient_clone:?}"
                            );

                            let _ = self_clone
                                .sender
                                .send_direct_message(&message_clone, recipient_clone)
                                .await;
                        });

                        outgoing_requests.push(AbortOnDropHandle::new(individual_sending_task));
                    }

                    sleep(self_clone.config.request_batch_interval).await;
                }
            }
        })))
    }

    /// The task responsible for receiving messages from the receiver and handling them
    async fn receiving_task(self: Arc<Self>, mut receiver: R) {
        // Upper bound the number of concurrently processed incoming requests
        let mut incoming_requests = NamedSemaphore::new(
            self.config.max_incoming_requests_per_key,
            Some(self.config.max_incoming_requests),
        );

        loop {
            match receiver.receive_message().await {
                Ok(message) => {
                    if let Err(e) = self.handle_message(&message, &mut incoming_requests) {
                        warn!("Received invalid message: {e:#}");
                    }
                },
                // An error here means the receiver will _NEVER_ receive any more messages
                Err(e) => {
                    error!("Request/response receive task exited: {e:#}");
                    return;
                },
            }
        }
    }

    /// Route a message by its framing, deserializing only what will be acted on
    fn handle_message(
        self: &Arc<Self>,
        message: &Received<K>,
        incoming_requests: &mut IncomingRequests<K>,
    ) -> Result<()> {
        match MessageFrame::parse(&message.bytes)? {
            MessageFrame::Request { body } => {
                let request = RequestMessage::from_bytes(body)?;
                // Before any permit or signature check, so that a request counts only
                // against the allowance of the sender the transport authenticated
                ensure!(
                    message.source_keys.contains(&request.public_key),
                    "request names key {}, which its sender does not hold; the sender holds [{}]",
                    request.public_key,
                    message
                        .source_keys
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                self.handle_request(request, message.source_keys.clone(), incoming_requests);
            },
            MessageFrame::Response { request_hash, body } => {
                self.handle_response(request_hash, body);
            },
        }
        Ok(())
    }

    /// Handle a request sent to us from a transport source that holds `source_keys`
    fn handle_request(
        self: &Arc<Self>,
        request_message: RequestMessage<Req, K>,
        source_keys: Vec<K>,
        incoming_requests: &mut IncomingRequests<K>,
    ) {
        trace!("Handling request {:?}", request_message);

        // Spawn a task to:
        // - Validate the request
        // - Derive the response data (check if we have it)
        // - Send the response to the requester
        let self_clone = Arc::clone(self);

        // Attempt to acquire a permit for the request. Warn if there are too many requests currently being processed
        // either globally or per source. A source holds one allowance, whichever of its keys the
        // request names, so it is kept under the source's smallest key.
        let source_key = source_keys
            .iter()
            .min()
            .unwrap_or(&request_message.public_key)
            .clone();
        let permit = incoming_requests.try_acquire(source_key);
        match permit {
            Ok(ref permit) => permit,
            Err(NamedSemaphoreError::PerKeyLimitReached) => {
                info!(
                    "Failed to process request from {}: too many requests from the same source \
                     are already being processed",
                    request_message.public_key
                );
                return;
            },
            Err(NamedSemaphoreError::GlobalLimitReached) => {
                info!(
                    "Failed to process request from {}: too many requests are already being \
                     processed",
                    request_message.public_key
                );
                return;
            },
        };

        tokio::spawn(async move {
            let result = timeout(self_clone.config.incoming_request_timeout, async move {
                // Validate the request message. This includes:
                // - Checking that its sender holds the key it names
                // - Checking the signature and making sure it's valid, or that a request
                //   without one is named by an SLH-DSA key
                // - Checking the timestamp and making sure it's not too old
                // - Calling the request's application-specific validation function
                request_message
                    .validate_from(self_clone.config.incoming_request_ttl, &source_keys)
                    .with_context(|| "failed to validate request")?;

                // Try to fetch the response data from the data source
                let response = self_clone
                    .data_source
                    .derive_response_for(&request_message.request)
                    .await
                    .with_context(|| "failed to derive response for request")?;

                // Create the response message and serialize it
                let response = Bytes::from(
                    Message::Response::<Req, K>(ResponseMessage {
                        request_hash: blake3::hash(&request_message.request.to_bytes()?),
                        response,
                    })
                    .to_bytes()
                    .with_context(|| "failed to serialize response message")?,
                );

                // Send the response to the requester
                self_clone
                    .sender
                    .send_direct_message(&response, request_message.public_key)
                    .await
                    .with_context(|| "failed to send response to requester")?;

                // Drop the permit
                _ = permit;
                drop(permit);

                Ok::<(), anyhow::Error>(())
            })
            .await
            .map_err(|_| anyhow::anyhow!("timed out while sending response"))
            .and_then(|result| result);

            if let Err(e) = result {
                debug!("Failed to send response to requester: {e:#}");
            }
        });
    }

    /// Handle a response sent to us: fan its serialized body out to every waiter registered for
    /// the request hash. Each waiter decodes the body itself, so a response nobody is waiting
    /// for costs no more than this lookup
    fn handle_response(&self, request_hash: RequestHash, body: &[u8]) {
        trace!("Handling response for request {request_hash}");

        // Snapshot the waiting senders so the lock is not held while sending
        let waiters: Vec<mpsc::Sender<Bytes>> = {
            let active_requests = self.active_requests.read();
            let Some(waiters) = active_requests.get(&request_hash) else {
                // Not an error: a response for a request that was already satisfied or timed out
                trace!("Received response for inactive request {request_hash}");
                return;
            };
            waiters.iter().map(|waiter| waiter.sender.clone()).collect()
        };

        // `try_send` drops the response when a waiter's buffer is full: that waiter is
        // backlogged with earlier candidates, and batched senders keep re-requesting until
        // satisfied. A waiter dropped concurrently just yields a `Closed` error, also ignored
        let body = Bytes::from(body.to_vec());
        for waiter in waiters {
            if let Err(mpsc::error::TrySendError::Full(_)) = waiter.try_send(Arc::clone(&body)) {
                debug!("Dropped response for request {request_hash}: waiter buffer full");
            }
        }
    }
}

/// A waiter registered by one [`RequestResponseInner::request`] call, to which incoming
/// responses for its request hash are delivered
struct Waiter {
    /// Identifies this waiter for deregistration when its receiver is dropped
    id: u64,
    /// Delivers the serialized bodies of candidate responses to the corresponding
    /// [`ResponseReceiver`]
    sender: mpsc::Sender<Bytes>,
}

/// Receives candidate responses for one [`RequestResponseInner::request`] call. Deregisters
/// the waiter when dropped, so map entries are cleaned up on success, timeout, and
/// cancellation alike
struct ResponseReceiver {
    /// The request hash this receiver's waiter is registered under
    request_hash: RequestHash,
    /// The id of this receiver's [`Waiter`]
    id: u64,
    /// Receives the serialized bodies of candidate responses
    receiver: mpsc::Receiver<Bytes>,
    /// The map to deregister from on drop
    active_requests: ActiveRequestsMap,
}

impl ResponseReceiver {
    async fn recv(&mut self) -> Option<Bytes> {
        self.receiver.recv().await
    }
}

impl Drop for ResponseReceiver {
    fn drop(&mut self) {
        let mut active_requests = self.active_requests.write();
        if let Some(waiters) = active_requests.get_mut(&self.request_hash) {
            waiters.retain(|waiter| waiter.id != self.id);
            if waiters.is_empty() {
                active_requests.remove(&self.request_hash);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize},
        },
    };

    use async_trait::async_trait;
    use hotshot_types::{consensus_signature::ConsensusPrivKey, signature_key::BLSPubKey};
    use rand::Rng;
    use tokio::{sync::mpsc, task::JoinSet};

    use super::*;

    /// A test sender that has a list of all the participants in the network
    #[derive(Clone)]
    pub struct TestSender {
        network: Arc<HashMap<BLSPubKey, mpsc::Sender<Received<BLSPubKey>>>>,
        /// The key of the participant that sends through this sender, which its messages
        /// arrive from
        key: BLSPubKey,
    }

    /// An implementation of the [`Sender`] trait for the [`TestSender`] type
    #[async_trait]
    impl Sender<BLSPubKey> for TestSender {
        async fn send_direct_message(&self, message: &Bytes, recipient: BLSPubKey) -> Result<()> {
            self.network
                .get(&recipient)
                .ok_or(anyhow::anyhow!("recipient not found"))?
                .send(Received {
                    source_keys: vec![self.key],
                    bytes: Arc::clone(message),
                })
                .await
                .map_err(|_| anyhow::anyhow!("failed to send message"))?;

            Ok(())
        }
    }

    // Implement the [`RecipientSource`] trait for the [`TestSender`] type
    #[async_trait]
    impl RecipientSource<TestRequest, BLSPubKey> for TestSender {
        async fn get_expected_responders(&self, _request: &TestRequest) -> Result<Vec<BLSPubKey>> {
            // Get all the participants in the network
            Ok(self.network.keys().copied().collect())
        }
    }

    // Create a test request that is just some bytes
    #[derive(Clone, Debug)]
    struct TestRequest(Vec<u8>);

    // Implement the [`Serializable`] trait for the [`TestRequest`] type
    impl Serializable for TestRequest {
        fn to_bytes(&self) -> Result<Vec<u8>> {
            Ok(self.0.clone())
        }

        fn from_bytes(bytes: &[u8]) -> Result<Self> {
            Ok(TestRequest(bytes.to_vec()))
        }
    }

    // Implement the [`Request`] trait for the [`TestRequest`] type
    impl Request for TestRequest {
        type Response = Vec<u8>;
        fn validate(&self) -> Result<()> {
            Ok(())
        }
    }

    // Create a test data source that pretends to have the data or not
    #[derive(Clone)]
    struct TestDataSource {
        /// Whether we have the data or not
        has_data: bool,
        /// The time at which the data will be available if we have it
        data_available_time: Instant,

        /// Whether or not the data will be taken once served
        take_data: bool,
        /// Whether or not the data has been taken
        taken: Arc<AtomicBool>,
    }

    #[async_trait]
    impl DataSource<TestRequest> for TestDataSource {
        async fn derive_response_for(&self, request: &TestRequest) -> Result<Vec<u8>> {
            // Return a response if we hit the hit rate
            if self.has_data && Instant::now() >= self.data_available_time {
                if self.take_data && !self.taken.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    return Err(anyhow::anyhow!("data already taken"));
                }
                Ok(blake3::hash(&request.0).as_bytes().to_vec())
            } else {
                Err(anyhow::anyhow!("did not have the data"))
            }
        }
    }

    /// Create and return a default protocol configuration
    fn default_protocol_config() -> RequestResponseConfig {
        RequestResponseConfig {
            incoming_request_ttl: Duration::from_secs(40),
            incoming_request_timeout: Duration::from_secs(40),
            request_batch_size: 10,
            request_batch_interval: Duration::from_millis(100),
            max_incoming_requests: 10,
            max_incoming_requests_per_key: 1,
        }
    }

    /// A participant: its sender, its inbox and its key pair
    type Participant = (
        TestSender,
        mpsc::Receiver<Received<BLSPubKey>>,
        (BLSPubKey, ConsensusPrivKey),
    );

    /// Create fully connected test networks with `num_participants` participants
    fn create_participants(num: usize) -> Vec<Participant> {
        // The entire network
        let mut network = HashMap::new();

        // All receivers in the network
        let mut receivers = Vec::new();

        // All keypairs in the network
        let mut keypairs = Vec::new();

        // For each participant,
        for i in 0..num {
            // Create a unique `BLSPubKey`
            let (public_key, private_key) =
                BLSPubKey::generated_from_seed_indexed([2; 32], i.try_into().unwrap());

            // Add the keypair to the list
            keypairs.push((public_key, private_key));

            // Create a channel for sending and receiving messages
            let (sender, receiver) = mpsc::channel::<Received<BLSPubKey>>(100);

            // Add the participant to the network
            network.insert(public_key, sender);

            // Add the receiver to the list of receivers
            receivers.push(receiver);
        }

        // Create a test sender per participant from the network
        let network = Arc::new(network);

        // Return all senders and receivers
        receivers
            .into_iter()
            .zip(keypairs)
            .map(|(r, k)| {
                let sender = TestSender {
                    network: Arc::clone(&network),
                    key: k.0,
                };
                (sender, r, k)
            })
            .collect()
    }

    /// The configuration for an integration test
    #[derive(Clone)]
    struct IntegrationTestConfig {
        /// The request response protocol configuration
        request_response_config: RequestResponseConfig,
        /// The number of participants in the network
        num_participants: usize,
        /// The number of participants that have the data
        num_participants_with_data: usize,
        /// The timeout for the requests
        request_timeout: Duration,
        /// The delay before the nodes have the data available
        data_available_delay: Duration,
    }

    /// The result of an integration test
    struct IntegrationTestResult {
        /// The number of nodes that received a response
        num_succeeded: usize,
    }

    /// Run an integration test with the given parameters
    async fn run_integration_test(config: IntegrationTestConfig) -> IntegrationTestResult {
        // Create a fully connected network with `num_participants` participants
        let participants = create_participants(config.num_participants);

        // Create a join set to wait for all the tasks to finish
        let mut join_set = JoinSet::new();

        // We need to keep these here so they don't get dropped
        let handles = Arc::new(Mutex::new(Vec::new()));

        // For each one, create a new [`RequestResponse`] protocol
        for (i, (sender, receiver, (public_key, private_key))) in
            participants.into_iter().enumerate()
        {
            let config_clone = config.request_response_config.clone();
            let handles_clone = Arc::clone(&handles);
            join_set.spawn(async move {
                let protocol = RequestResponse::new(
                    config_clone,
                    sender.clone(),
                    receiver,
                    sender,
                    TestDataSource {
                        has_data: i < config.num_participants_with_data,
                        data_available_time: Instant::now() + config.data_available_delay,
                        take_data: false,
                        taken: Arc::new(AtomicBool::new(false)),
                    },
                );

                // Add the handle to the handles list so it doesn't get dropped and
                // cancelled
                #[allow(clippy::used_underscore_binding)]
                handles_clone
                    .lock()
                    .unwrap()
                    .push(Arc::clone(&protocol._receiving_task_handle));

                // Create a random request
                let request = TestRequest(vec![rand::thread_rng().r#gen(); 100]);

                // Get the hash of the request
                let request_hash = blake3::hash(&request.0).as_bytes().to_vec();

                // Create a new request message
                let request = RequestMessage::new_signed(&public_key, &private_key, &request)
                    .expect("failed to create request message");

                // Request the data from the protocol
                let response = protocol
                    .request(
                        request,
                        config.request_timeout,
                        |_request, response| async move { Ok(response) },
                    )
                    .await?;

                // Make sure the response is the hash of the request
                assert_eq!(response, request_hash);

                Ok::<(), anyhow::Error>(())
            });
        }

        // Wait for all the tasks to finish
        let mut num_succeeded = config.num_participants;
        while let Some(result) = join_set.join_next().await {
            if result.is_err() || result.unwrap().is_err() {
                num_succeeded -= 1;
            }
        }

        IntegrationTestResult { num_succeeded }
    }

    /// Test the integration of the protocol with 50% of the participants having the data
    #[tokio::test(flavor = "multi_thread")]
    async fn test_integration_50_0s() {
        // Build a config
        let config = IntegrationTestConfig {
            request_response_config: default_protocol_config(),
            num_participants: 100,
            num_participants_with_data: 50,
            request_timeout: Duration::from_secs(40),
            data_available_delay: Duration::from_secs(0),
        };

        // Run the test, making sure all the requests succeed
        let result = run_integration_test(config).await;
        assert_eq!(result.num_succeeded, 100);
    }

    /// Test the integration of the protocol when nobody has the data. Make sure we don't
    /// get any responses
    #[tokio::test(flavor = "multi_thread")]
    async fn test_integration_0() {
        // Build a config
        let config = IntegrationTestConfig {
            request_response_config: default_protocol_config(),
            num_participants: 100,
            num_participants_with_data: 0,
            request_timeout: Duration::from_secs(40),
            data_available_delay: Duration::from_secs(0),
        };

        // Run the test
        let result = run_integration_test(config).await;

        // Make sure all the requests succeeded
        assert_eq!(result.num_succeeded, 0);
    }

    /// Test the integration of the protocol when one node has the data after
    /// a delay of 1s
    #[tokio::test(flavor = "multi_thread")]
    async fn test_integration_1_1s() {
        // Build a config
        let config = IntegrationTestConfig {
            request_response_config: default_protocol_config(),
            num_participants: 100,
            num_participants_with_data: 1,
            request_timeout: Duration::from_secs(40),
            data_available_delay: Duration::from_secs(2),
        };

        // Run the test
        let result = run_integration_test(config).await;

        // Make sure all the requests succeeded
        assert_eq!(result.num_succeeded, 100);
    }

    /// Test that we can join an existing request for the same data and get the same (single) response
    #[tokio::test(flavor = "multi_thread")]
    async fn test_join_existing_request() {
        // Build a config
        let config = default_protocol_config();

        // Create two participants
        let mut participants = Vec::new();

        for (sender, receiver, (public_key, private_key)) in create_participants(2) {
            // For each, create a new [`RequestResponse`] protocol
            let protocol = RequestResponse::new(
                config.clone(),
                sender.clone(),
                receiver,
                sender,
                TestDataSource {
                    take_data: true,
                    has_data: true,
                    data_available_time: Instant::now() + Duration::from_secs(2),
                    taken: Arc::new(AtomicBool::new(false)),
                },
            );

            // Add the participants to the list
            participants.push((protocol, public_key, private_key));
        }

        // Take the first participant
        let one = Arc::new(participants.remove(0));

        // Create the request that they should all be able to join on
        let request = TestRequest(vec![rand::thread_rng().r#gen(); 100]);

        // Create a join set to wait for all the tasks to finish
        let mut join_set = JoinSet::new();

        // Make 10 requests with the same hash
        for _ in 0..10 {
            // Clone the first participant
            let one_clone = Arc::clone(&one);

            // Clone the request
            let request_clone = request.clone();

            // Spawn a task to request the data
            join_set.spawn(async move {
                // Create a new, signed request message
                let request_message =
                    RequestMessage::new_signed(&one_clone.1, &one_clone.2, &request_clone)?;

                // Start requesting it
                one_clone
                    .0
                    .request(
                        request_message,
                        Duration::from_secs(20),
                        |_request, response| async move { Ok(response) },
                    )
                    .await?;

                Ok::<(), anyhow::Error>(())
            });
        }

        // Wait for all the tasks to finish, making sure they all succeed
        while let Some(result) = join_set.join_next().await {
            result
                .expect("failed to join task")
                .expect("failed to request data");
        }
    }

    /// The concrete protocol type used in tests
    type TestProtocol = RequestResponse<
        TestSender,
        mpsc::Receiver<Received<BLSPubKey>>,
        TestRequest,
        TestSender,
        TestDataSource,
        BLSPubKey,
    >;

    /// Create a protocol per participant, where each participant may or may not have the data
    fn create_protocols(
        num: usize,
        has_data: bool,
    ) -> Vec<(TestProtocol, (BLSPubKey, ConsensusPrivKey))> {
        create_participants(num)
            .into_iter()
            .map(|(sender, receiver, keypair)| {
                let protocol = RequestResponse::new(
                    default_protocol_config(),
                    sender.clone(),
                    receiver,
                    sender,
                    TestDataSource {
                        has_data,
                        data_available_time: Instant::now(),
                        take_data: false,
                        taken: Arc::new(AtomicBool::new(false)),
                    },
                );
                (protocol, keypair)
            })
            .collect()
    }

    /// A recipient source that never returns, standing in for one stuck behind consensus
    struct StalledRecipientSource;

    #[async_trait]
    impl RecipientSource<TestRequest, BLSPubKey> for StalledRecipientSource {
        async fn get_expected_responders(&self, _request: &TestRequest) -> Result<Vec<BLSPubKey>> {
            std::future::pending().await
        }
    }

    /// Test that the request deadline also covers sending, so a stalled send still times out
    #[tokio::test(flavor = "multi_thread")]
    async fn test_timeout_covers_sending() {
        let (sender, receiver, (public_key, private_key)) = create_participants(1).remove(0);
        let protocol = RequestResponse::new(
            default_protocol_config(),
            sender,
            receiver,
            StalledRecipientSource,
            TestDataSource {
                has_data: false,
                data_available_time: Instant::now(),
                take_data: false,
                taken: Arc::new(AtomicBool::new(false)),
            },
        );

        let request_message =
            RequestMessage::new_signed(&public_key, &private_key, &TestRequest(vec![1, 2, 3]))
                .expect("failed to create request message");

        let result = timeout(
            Duration::from_secs(5),
            protocol.request(
                request_message,
                Duration::from_millis(250),
                |_request, response| async move { Ok(response) },
            ),
        )
        .await
        .expect("request outlived its own timeout");
        assert!(matches!(result, Err(RequestError::Timeout)));
    }

    /// Test that a timed-out request deregisters its waiter (active-requests map leak regression)
    #[tokio::test(flavor = "multi_thread")]
    async fn test_waiter_cleanup_on_timeout() {
        // Nobody has the data, so the request must time out
        let mut protocols = create_protocols(2, false);
        let (protocol, (public_key, private_key)) = protocols.remove(0);

        let request_message =
            RequestMessage::new_signed(&public_key, &private_key, &TestRequest(vec![1, 2, 3]))
                .expect("failed to create request message");

        let result = protocol
            .request(
                request_message,
                Duration::from_millis(250),
                |_request, response| async move { Ok(response) },
            )
            .await;
        assert!(matches!(result, Err(RequestError::Timeout)));

        // The waiter must have deregistered itself
        assert!(protocol.active_requests.read().is_empty());
    }

    /// Test that two concurrent requests for the same data can validate to different output
    /// types. With the previous type-erased validation this would have failed at runtime with
    /// a downcast error
    #[tokio::test(flavor = "multi_thread")]
    async fn test_join_with_different_output_types() {
        let protocols = create_protocols(2, true);
        let (requester, (public_key, private_key)) = &protocols[0];

        let request = TestRequest(vec![5; 100]);
        let expected = blake3::hash(&request.0).as_bytes().to_vec();

        let request_message_1 = RequestMessage::new_signed(public_key, private_key, &request)
            .expect("failed to create request message");
        let request_message_2 = RequestMessage::new_signed(public_key, private_key, &request)
            .expect("failed to create request message");

        // One caller validates to the raw bytes, the other to their length
        let (bytes, length) = tokio::join!(
            requester.request(
                request_message_1,
                Duration::from_secs(20),
                |_request, response| async move { Ok(response) },
            ),
            requester.request(
                request_message_2,
                Duration::from_secs(20),
                |_request, response| async move { Ok(response.len()) },
            )
        );

        assert_eq!(bytes.expect("bytes request failed"), expected);
        assert_eq!(length.expect("length request failed"), expected.len());
    }

    /// Test that an invalid response does not complete a request, but a later valid one does
    #[tokio::test(flavor = "multi_thread")]
    async fn test_invalid_then_valid_response() {
        let protocols = create_protocols(2, true);
        let (requester, (public_key, private_key)) = &protocols[0];

        // Reject the first response we see and accept any later one
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_clone = Arc::clone(&attempts);
        let validation_fn = move |_request: &TestRequest, response: Vec<u8>| {
            let attempts = Arc::clone(&attempts_clone);
            async move {
                if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    return Err(anyhow::anyhow!("rejecting the first response"));
                }
                Ok(response)
            }
        };

        let request = TestRequest(vec![7; 100]);
        let request_message = RequestMessage::new_signed(public_key, private_key, &request)
            .expect("failed to create request message");
        let response = requester
            .request(request_message, Duration::from_secs(20), validation_fn)
            .await
            .expect("request failed");

        assert_eq!(response, blake3::hash(&request.0).as_bytes().to_vec());
        assert!(attempts.load(std::sync::atomic::Ordering::SeqCst) >= 2);

        // The waiter must have deregistered itself on success as well
        assert!(requester.active_requests.read().is_empty());
    }

    /// Test that malformed frames and responses to requests nobody made are ignored without
    /// disturbing an in-flight request
    #[tokio::test(flavor = "multi_thread")]
    async fn test_malformed_messages_are_ignored() {
        let protocols = create_protocols(2, true);
        let (requester, (public_key, private_key)) = &protocols[0];
        let inbox = requester
            .sender
            .network
            .get(public_key)
            .expect("requester has an inbox");

        // Queue junk ahead of any real response: an empty message, an unknown type byte, a
        // response too short to carry a hash, and a well-formed response to an unknown request
        let mut unknown_response = vec![1];
        unknown_response.extend_from_slice(blake3::hash(b"nobody asked").as_bytes());
        unknown_response.extend_from_slice(b"payload");
        for junk in [vec![], vec![7], vec![1; 20], unknown_response] {
            inbox
                .send(Received {
                    source_keys: vec![*public_key],
                    bytes: Bytes::from(junk),
                })
                .await
                .expect("failed to inject");
        }

        let request = TestRequest(vec![11; 100]);
        let request_message = RequestMessage::new_signed(public_key, private_key, &request)
            .expect("failed to create request message");
        let response = requester
            .request(
                request_message,
                Duration::from_secs(20),
                |_request, response| async move { Ok(response) },
            )
            .await
            .expect("request failed");

        assert_eq!(response, blake3::hash(&request.0).as_bytes().to_vec());
        assert!(requester.active_requests.read().is_empty());
    }
}
