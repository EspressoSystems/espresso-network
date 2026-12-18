use std::{
    io::{Cursor, Read, Write},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use hotshot_types::traits::signature_key::{SchemeId, SignatureKey};

use super::{RequestHash, Serializable, request::Request};

/// The outer message type for the request-response protocol. Can either be a request or a response
#[derive(Clone, Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub enum Message<R: Request, K: SignatureKey> {
    /// A request
    Request(RequestMessage<R, K>),
    /// A response
    Response(ResponseMessage<R>),
}

/// A request message, which includes the requester's public key, the request's signature, a timestamp, and the request itself
#[derive(Clone, Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub struct RequestMessage<R: Request, K: SignatureKey> {
    /// The requester's public key
    pub public_key: K,
    /// The requester's signature over the [the actual request content + timestamp]
    pub signature: K::PureAssembledSignatureType,
    /// The timestamp of when the request was sent (in seconds since the Unix epoch). We use this to
    /// ensure that the request is not old, which is useful for preventing replay attacks.
    pub timestamp_unix_seconds: u64,
    /// The actual request data. This is from the application
    pub request: R,
}

/// A response message, which includes the hash of the request we're responding to and the response itself.
#[derive(Clone, Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub struct ResponseMessage<R: Request> {
    /// The hash of the application-specific request we're responding to. The hash is a free way
    /// to identify the request and weed out any potential incompatibilities
    pub request_hash: RequestHash,
    /// The actual response content
    pub response: R::Response,
}

/// The type byte that prefixes a serialized [`Message::Request`]
const REQUEST_TAG: u8 = 0;
/// The type byte that prefixes a serialized [`Message::Response`]
const RESPONSE_TAG: u8 = 1;

/// A serialized [`Message`] with only its framing parsed: the type byte, and for a response the
/// request hash. The receiver uses it to route a response to its waiters, or drop it, without
/// deserializing the body
#[derive(Clone, Copy, Debug)]
pub enum MessageFrame<'a> {
    /// A request. `body` is a serialized [`RequestMessage`]
    Request { body: &'a [u8] },
    /// A response to the request with `request_hash`. `body` is a serialized response
    Response {
        request_hash: RequestHash,
        body: &'a [u8],
    },
}

impl<'a> MessageFrame<'a> {
    /// Parse the framing of a serialized [`Message`]
    ///
    /// # Errors
    /// - If the message is empty or has an unknown type byte
    /// - If a response is too short to hold a request hash
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        let (&type_byte, body) = bytes.split_first().context("empty message")?;

        match type_byte {
            REQUEST_TAG => Ok(Self::Request { body }),
            RESPONSE_TAG => {
                let (request_hash, body) = split_request_hash(body)?;
                Ok(Self::Response { request_hash, body })
            },
            _ => Err(anyhow::anyhow!("invalid message type")),
        }
    }
}

impl<R: Request, K: SignatureKey> RequestMessage<R, K> {
    /// Create a new signed request message from a request. A request named by an SLH-DSA key
    /// carries the placeholder of [`SignatureKey::placeholder_signature`] instead of a
    /// signature: the responder checks its sender against the transport (see
    /// [`RequestMessage::validate_from`]).
    ///
    /// # Errors
    /// - If the request's content cannot be serialized
    /// - If the request cannot be signed
    ///
    /// # Panics
    /// - If time is not monotonic
    pub fn new_signed(public_key: &K, private_key: &K::PrivateKey, request: &R) -> Result<Self>
    where
        <K as SignatureKey>::SignError: 'static,
    {
        // Get the current timestamp
        let timestamp_unix_seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time went backwards")
            .as_secs();

        // Concatenate the content and timestamp
        let content_to_sign = [
            request
                .to_bytes()
                .with_context(|| "failed to serialize request content")?
                .as_slice(),
            timestamp_unix_seconds.to_le_bytes().as_slice(),
            b"espresso-request-response",
        ]
        .concat();

        // Sign the actual request content (+ a namespace) with the private key, in
        // the scheme of the public key that the responder checks it with
        let signature = match public_key.scheme() {
            SchemeId::SlhDsa => K::placeholder_signature(),
            SchemeId::Bls => K::sign(private_key, &content_to_sign, SchemeId::Bls)
                .with_context(|| "failed to sign message")?,
        };

        // Return the newly signed request message
        Ok(RequestMessage {
            public_key: public_key.clone(),
            signature,
            timestamp_unix_seconds,
            request: request.clone(),
        })
    }

    /// Validate the [`RequestMessage`], checking the signature and the timestamp and
    /// calling the request's application-specific validation function. It rejects the
    /// placeholder of [`SignatureKey::placeholder_signature`]: a request from the network is
    /// checked with [`RequestMessage::validate_from`], which knows its sender's keys.
    ///
    /// # Errors
    /// - If the request's signature is invalid
    /// - If the request is too old
    ///
    /// # Panics
    /// - If time is not monotonic
    pub fn validate(&self, incoming_request_ttl: Duration) -> Result<()> {
        self.ensure_fresh(incoming_request_ttl)?;
        self.ensure_signed()?;

        // Call the request's application-specific validation function
        self.request.validate()
    }

    /// Validate a [`RequestMessage`] that arrived from a transport source the network
    /// authenticated, which holds `source_keys`: as [`RequestMessage::validate`] does, except
    /// that a request named by an SLH-DSA key among `source_keys` may carry the placeholder of
    /// [`SignatureKey::placeholder_signature`] instead of a signature.
    ///
    /// # Errors
    /// - If `source_keys` does not hold the request's key
    /// - If the request carries the placeholder and is not named by an SLH-DSA key
    /// - Otherwise as [`RequestMessage::validate`]
    pub fn validate_from(&self, incoming_request_ttl: Duration, source_keys: &[K]) -> Result<()> {
        ensure!(
            source_keys.contains(&self.public_key),
            "request names key {}, which its sender does not hold",
            self.public_key
        );
        self.ensure_fresh(incoming_request_ttl)?;
        if K::is_placeholder(&self.signature) {
            ensure!(
                self.public_key.scheme() == SchemeId::SlhDsa,
                "a request named by a BLS key must be signed"
            );
        } else {
            self.ensure_signed()?;
        }

        // Call the request's application-specific validation function
        self.request.validate()
    }

    /// Make sure the request is not too old
    ///
    /// # Panics
    /// - If time is not monotonic
    fn ensure_fresh(&self, incoming_request_ttl: Duration) -> Result<()> {
        ensure!(
            self.timestamp_unix_seconds
                .saturating_add(incoming_request_ttl.as_secs())
                >= SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .expect("time went backwards")
                    .as_secs(),
            "request is too old"
        );
        Ok(())
    }

    /// Check the signature over the request content and timestamp
    fn ensure_signed(&self) -> Result<()> {
        ensure!(
            self.public_key.validate(
                &self.signature,
                &[
                    self.request.to_bytes()?,
                    self.timestamp_unix_seconds.to_le_bytes().to_vec(),
                    b"espresso-request-response".to_vec(),
                ]
                .concat(),
            ),
            "invalid request signature"
        );
        Ok(())
    }
}

/// A blanket implementation of the [`Serializable`] trait for any [`Message`]
impl<R: Request, K: SignatureKey> Serializable for Message<R, K> {
    /// Converts any [`Message`] to bytes if the content is also [`Serializable`]
    fn to_bytes(&self) -> Result<Vec<u8>> {
        // Create a buffer for the bytes
        let mut bytes = Vec::new();

        // Convert the message to bytes based on the type. By default it is just type-prefixed
        match self {
            Message::Request(request_message) => {
                // Write the type (request)
                bytes.push(REQUEST_TAG);

                // Write the request content
                bytes.extend_from_slice(request_message.to_bytes()?.as_slice());
            },
            Message::Response(response_message) => {
                // Write the type (response)
                bytes.push(RESPONSE_TAG);

                // Write the response content
                bytes.extend_from_slice(response_message.to_bytes()?.as_slice());
            },
        };

        Ok(bytes)
    }

    /// Convert bytes to a [`Message`]
    fn from_bytes(bytes: &[u8]) -> Result<Self> {
        Ok(match MessageFrame::parse(bytes)? {
            MessageFrame::Request { body } => Message::Request(RequestMessage::from_bytes(body)?),
            MessageFrame::Response { request_hash, body } => Message::Response(ResponseMessage {
                request_hash,
                response: R::Response::from_bytes(body)?,
            }),
        })
    }
}

impl<R: Request, K: SignatureKey> Serializable for RequestMessage<R, K> {
    fn to_bytes(&self) -> Result<Vec<u8>> {
        // Create a buffer for the bytes
        let mut bytes = Vec::new();

        // Write the public key (length-prefixed)
        write_length_prefixed(&mut bytes, &self.public_key.to_bytes())?;

        // Write the signature (length-prefixed)
        write_length_prefixed(&mut bytes, &bincode::serialize(&self.signature)?)?;

        // Write the timestamp
        bytes.write_all(&self.timestamp_unix_seconds.to_le_bytes())?;

        // Write the actual request
        bytes.write_all(self.request.to_bytes()?.as_slice())?;

        Ok(bytes)
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self> {
        // Create a cursor so we can easily read the bytes in order
        let mut bytes = Cursor::new(bytes);

        // Read the public key (length-prefixed)
        let public_key = K::from_bytes(&read_length_prefixed(&mut bytes)?)?;

        // Read the signature (length-prefixed)
        let signature = bincode::deserialize(&read_length_prefixed(&mut bytes)?)?;

        // Read the timestamp as a [`u64`]
        let timestamp = bytes.read_u64::<LittleEndian>()?;

        // Deserialize the request
        let request = R::from_bytes(&read_to_end(&mut bytes)?)?;

        Ok(Self {
            public_key,
            signature,
            timestamp_unix_seconds: timestamp,
            request,
        })
    }
}

impl<R: Request> Serializable for ResponseMessage<R> {
    fn to_bytes(&self) -> Result<Vec<u8>> {
        // Create a buffer for the bytes
        let mut bytes = Vec::new();

        // Write the request hash as bytes
        bytes.write_all(self.request_hash.as_bytes())?;

        // Write the response content
        bytes.write_all(self.response.to_bytes()?.as_slice())?;

        Ok(bytes)
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let (request_hash, body) = split_request_hash(bytes)?;
        Ok(Self {
            request_hash,
            response: R::Response::from_bytes(body)?,
        })
    }
}

/// Split the request hash prefix off a serialized [`ResponseMessage`]
fn split_request_hash(bytes: &[u8]) -> Result<(RequestHash, &[u8])> {
    let (hash, body) = bytes
        .split_at_checked(blake3::OUT_LEN)
        .context("response message is shorter than a request hash")?;
    let hash: [u8; blake3::OUT_LEN] = hash.try_into()?;
    Ok((RequestHash::from(hash), body))
}

/// A helper function to write a length-prefixed value to a writer
fn write_length_prefixed<W: Write>(writer: &mut W, value: &[u8]) -> Result<()> {
    // Write the length of the value as a u32
    writer.write_u32::<LittleEndian>(
        u32::try_from(value.len()).with_context(|| "value was too large")?,
    )?;

    // Write the (already serialized) value
    writer.write_all(value)?;
    Ok(())
}

/// A helper function to read a length-prefixed value from a reader
fn read_length_prefixed<R: Read>(reader: &mut R) -> Result<Vec<u8>> {
    // Read the length of the value as a u32
    let length = u64::from(reader.read_u32::<LittleEndian>()?);

    let mut value = Vec::with_capacity(length.min(64 * 1024) as usize);
    let read = reader.take(length).read_to_end(&mut value)?;
    if read as u64 != length {
        return Err(anyhow::anyhow!("length prefix exceeds available data"));
    }
    Ok(value)
}

/// A helper function to read to the end of the reader
fn read_to_end<R: Read>(reader: &mut R) -> Result<Vec<u8>> {
    let mut value = Vec::new();
    reader.read_to_end(&mut value)?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use hotshot_types::{signature_key::BLSPubKey, traits::signature_key::SchemeId};
    use rand::Rng;

    use super::*;

    // A testing implementation of the [`Serializable`] trait for [`Vec<u8>`]
    impl Serializable for Vec<u8> {
        fn to_bytes(&self) -> Result<Vec<u8>> {
            Ok(self.clone())
        }
        fn from_bytes(bytes: &[u8]) -> Result<Self> {
            Ok(bytes.to_vec())
        }
    }

    /// A testing implementation of the [`Request`] trait for [`Vec<u8>`]
    impl Request for Vec<u8> {
        type Response = Vec<u8>;

        fn validate(&self) -> Result<()> {
            Ok(())
        }
    }

    /// Tests that properly signed requests are validated correctly and that invalid requests
    /// (bad timestamp/signature) are rejected
    #[test]
    fn test_request_validation() {
        // Create some RNG
        let mut rng = rand::thread_rng();

        for _ in 0..100 {
            // Create a random keypair
            let (public_key, private_key) =
                BLSPubKey::generated_from_seed_indexed([1; 32], rng.r#gen::<u64>());

            // Create a valid request with some random content
            let mut request = RequestMessage::new_signed(
                &public_key,
                &private_key,
                &vec![rng.r#gen::<u8>(); rng.gen_range(1..10000)],
            )
            .expect("Failed to create signed request");

            let (should_be_valid, request_ttl) = match rng.gen_range(0..4) {
                0 => (true, Duration::from_secs(1)),

                1 => {
                    // Alter the requests's actual content
                    request.request[0] = !request.request[0];

                    // It should not be valid anymore
                    (false, Duration::from_secs(1))
                },

                2 => {
                    // Alter the timestamp
                    request.timestamp_unix_seconds += 1000;

                    // It should not be valid anymore
                    (false, Duration::from_secs(1))
                },

                3 => {
                    // Change the request ttl to be 0. This should make the request
                    // invalid immediately
                    (true, Duration::from_secs(0))
                },

                _ => unreachable!(),
            };

            // Validate the request
            assert_eq!(request.validate(request_ttl).is_ok(), should_be_valid);
        }
    }

    /// Tests that messages are serialized and deserialized correctly
    #[test]
    fn test_message_parity() {
        for _ in 0..100 {
            // Create some RNG
            let mut rng = rand::thread_rng();

            // Generate a random message type
            let is_request = rng.r#gen::<u8>() % 2 == 0;

            // The request content will be a random vector of bytes
            let request = vec![rng.r#gen::<u8>(); rng.gen_range(0..10000)];

            // Create a message
            let message = if is_request {
                // Create a random keypair
                let (public_key, private_key) =
                    BLSPubKey::generated_from_seed_indexed([1; 32], rng.r#gen::<u64>());

                // Create a new signed request
                let request = RequestMessage::new_signed(&public_key, &private_key, &request)
                    .expect("Failed to create signed request");

                Message::Request(request)
            } else {
                // Create a response message
                Message::Response(ResponseMessage {
                    request_hash: blake3::hash(&request),
                    response: vec![rng.r#gen::<u8>(); rng.gen_range(0..10000)],
                })
            };

            // Serialize the message
            let serialized = message.to_bytes().expect("Failed to serialize message");

            // Deserialize the message
            let deserialized =
                Message::from_bytes(&serialized).expect("Failed to deserialize message");

            // Assert that the deserialized message is the same as the original message
            assert_eq!(message, deserialized);

            // The frame alone must agree with the full deserialization
            let frame = MessageFrame::parse(&serialized).expect("Failed to parse frame");
            match (&message, frame) {
                (Message::Request(_), MessageFrame::Request { .. }) => {},
                (Message::Response(response), MessageFrame::Response { request_hash, .. }) => {
                    assert_eq!(request_hash, response.request_hash);
                },
                (message, frame) => panic!("frame {frame:?} does not match {message:?}"),
            }
        }
    }

    /// Pins the bytes of a request. The framing is hand-written rather than serde: the key is its
    /// untagged `to_bytes` and the signature its bincode, each behind a length prefix.
    #[test]
    fn test_request_message_reference_bytes() {
        const REFERENCE_REQUEST_MESSAGE: &str = concat!(
            // key length
            "40000000",
            // key, `to_bytes`
            "614329eb6b1fb8763887b51cdcdba20fe88a6b969a27b5df6a87971568b8ae05",
            "2c972e928bd51349adc64507d49043cbd3246eeccde68ccc0bf6058ab2ce95ad",
            // signature length
            "60000000",
            // signature, bincode of its `TaggedBase64`: lengths and the `BLS_SIG` tag
            "58000000000000000700000000000000424c535f5349474000000000000000",
            "d626759a17b13c4de99339ab9ce67fed300ab36032f31ce1153918abb438b60c",
            "58dc24939af61df5c7cfd7923ceb8de8ad1da557efe834f7084a6877e34bba98",
            "39",
            // timestamp
            "00f1536500000000",
            // request
            "010203",
        );

        let (public_key, private_key) = BLSPubKey::generated_from_seed_indexed([1; 32], 0);
        let request = vec![1, 2, 3];
        let timestamp_unix_seconds = 1_700_000_000_u64;
        let signed_content = [
            request.as_slice(),
            timestamp_unix_seconds.to_le_bytes().as_slice(),
            b"espresso-request-response",
        ]
        .concat();
        let message = RequestMessage {
            public_key,
            signature: BLSPubKey::sign(&private_key, &signed_content, SchemeId::Bls).unwrap(),
            timestamp_unix_seconds,
            request,
        };

        let bytes = message.to_bytes().unwrap();
        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, REFERENCE_REQUEST_MESSAGE);
        assert_eq!(RequestMessage::from_bytes(&bytes).unwrap(), message);
    }

    /// Tests that malformed framing is rejected before any body would be deserialized
    #[test]
    fn test_frame_rejects_malformed_messages() {
        assert!(MessageFrame::parse(&[]).is_err(), "empty message");
        assert!(MessageFrame::parse(&[2]).is_err(), "unknown type byte");
        assert!(
            MessageFrame::parse(&[RESPONSE_TAG; 20]).is_err(),
            "response shorter than a hash"
        );
        assert!(matches!(
            MessageFrame::parse(&[REQUEST_TAG]),
            Ok(MessageFrame::Request { body: &[] })
        ));
    }

    /// Tests that length-prefixed values are read and written correctly
    #[test]
    fn test_length_prefix_parity() {
        // Create some RNG
        let mut rng = rand::thread_rng();

        for _ in 0..100 {
            // Create a buffer to test over
            let mut bytes = Vec::new();

            // Generate the value to test over
            let value = vec![rng.r#gen::<u8>(); rng.gen_range(0..10000)];

            // Write the length-prefixed value
            write_length_prefixed(&mut bytes, &value).unwrap();

            // Create a reader from the bytes
            let mut reader = Cursor::new(bytes);

            // Read the length-prefixed value
            let value = read_length_prefixed(&mut reader).unwrap();
            assert_eq!(value, value);
        }
    }
}
