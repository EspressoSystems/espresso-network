//! The records that make the API services of the validators findable, as validators sign them.
//!
//! At the start of each epoch, every validator signs a record for that epoch with the URL of its
//! API service, and the key it signs its requests to API services with if it has one. Its
//! consensus node sends the record to every other consensus node, and API services list the
//! records they get from their consensus node. A client checks each signature against the stake
//! table of the record's epoch, so it need not trust the service that lists them.
//!
//! A record is signed as encoded, in the protobuf message `ServiceRecord`, and travels as those
//! bytes, inside a `SignedServiceRecord`. A reader checks the signature over the bytes it received
//! and skips fields it does not know, so a record can gain fields that older readers still verify
//! and pass on unchanged.

use std::cmp::Ordering;

use bytes::Bytes;
use hotshot_types::{
    data::EpochNumber,
    traits::{node_implementation::NodeType, signature_key::SignatureKey},
};
use prost::Message;
use url::Url;

use crate::proto::{self, service_record::ApiKey as ProtoApiKey};

/// The longest API URL a record may carry, in bytes, as encoded.
pub const MAX_API_URL_LEN: usize = 2048;

/// The largest encoded record, in bytes, including fields a reader does not know. Records travel
/// to every node as received, so this bounds what a validator can make all of them hold.
pub const MAX_RECORD_LEN: usize = 4096;

/// The largest encoded signed record, in bytes.
pub const MAX_SIGNED_RECORD_LEN: usize = 8192;

/// Separates what validators sign for records from everything else they sign.
const DOMAIN: &[u8] = b"espresso-service-record-v1";

/// What a validator tells the network about its API service in an epoch.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ServiceRecord {
    /// The epoch whose stake table the validator is in.
    pub epoch: EpochNumber,

    /// The URL of the validator's API service, `http` or `https`.
    pub api_url: Url,

    /// Orders the records of one validator in an epoch: a higher sequence number replaces a lower
    /// one.
    pub sequence: u64,

    /// The key the validator identifies itself with when it makes requests to API services.
    /// `None` if the record has none, or has one of a kind this reader does not know, which a
    /// reader cannot tell apart: either way it cannot accept that validator's requests.
    pub api_key: Option<ApiKey>,
}

/// The public key a validator identifies itself with when it makes requests to API services, from
/// its API service or its consensus node. The requester signs each request with the matching
/// private key, and an API service rejects requests that no key of a valid record signed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ApiKey {
    Ed25519([u8; 32]),
}

/// Why a record is not valid.
#[derive(Debug, thiserror::Error)]
pub enum InvalidRecord {
    #[error("undecodable record: {0}")]
    Undecodable(#[from] prost::DecodeError),

    #[error("invalid API URL: {0}")]
    Url(#[from] url::ParseError),

    #[error("the API URL has scheme {0}, not http or https")]
    Scheme(String),

    #[error("the API URL is longer than {MAX_API_URL_LEN} bytes")]
    UrlTooLong,

    #[error("the record is longer than {MAX_RECORD_LEN} bytes")]
    TooLong,

    #[error("an Ed25519 key of {0} bytes, not 32")]
    KeyLength(usize),

    #[error("the signed record is longer than {MAX_SIGNED_RECORD_LEN} bytes")]
    SignedTooLong,

    #[error("undecodable signer key: {0}")]
    Signer(String),

    #[error("undecodable signature: {0}")]
    UndecodableSignature(#[from] bincode::Error),

    #[error("the signature does not match the record")]
    Signature,
}

impl ServiceRecord {
    /// The record signed by the validator with `public_key`.
    pub fn sign<T: NodeType>(
        &self,
        public_key: T::SignatureKey,
        private_key: &<T::SignatureKey as SignatureKey>::PrivateKey,
    ) -> Result<SignedServiceRecord<T>, <T::SignatureKey as SignatureKey>::SignError> {
        let record = self.encode();
        let scheme = public_key.scheme();
        let signature = T::SignatureKey::sign(private_key, &signed_bytes(&record), scheme)?;
        Ok(SignedServiceRecord {
            record,
            signer: public_key,
            signature,
        })
    }

    /// The record as validators sign it.
    pub fn encode(&self) -> Bytes {
        let api_key = self.api_key.map(|key| match key {
            ApiKey::Ed25519(key) => ProtoApiKey::Ed25519(Bytes::copy_from_slice(&key)),
        });
        proto::ServiceRecord {
            epoch: self.epoch.u64(),
            api_url: self.api_url.to_string(),
            sequence: self.sequence,
            api_key,
        }
        .encode_to_vec()
        .into()
    }

    /// The record encoded in `bytes`, skipping fields this reader does not know.
    pub fn decode(bytes: &[u8]) -> Result<Self, InvalidRecord> {
        if bytes.len() > MAX_RECORD_LEN {
            return Err(InvalidRecord::TooLong);
        }
        let record = proto::ServiceRecord::decode(bytes)?;
        // As encoded: parsing normalizes, and can shorten what the record carries.
        if record.api_url.len() > MAX_API_URL_LEN {
            return Err(InvalidRecord::UrlTooLong);
        }
        let api_url = Url::parse(&record.api_url)?;
        if !matches!(api_url.scheme(), "http" | "https") {
            return Err(InvalidRecord::Scheme(api_url.scheme().to_owned()));
        }
        let api_key = match record.api_key {
            Some(ProtoApiKey::Ed25519(key)) => Some(ApiKey::Ed25519(
                key.as_ref()
                    .try_into()
                    .map_err(|_| InvalidRecord::KeyLength(key.len()))?,
            )),
            None => None,
        };
        Ok(Self {
            epoch: EpochNumber::new(record.epoch),
            api_url,
            sequence: record.sequence,
            api_key,
        })
    }
}

/// A record with the signature of the validator it describes, encoded as the protobuf message
/// `SignedServiceRecord`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SignedServiceRecord<T: NodeType> {
    /// The encoded record, exactly as signed.
    pub record: Bytes,
    pub signer: T::SignatureKey,
    pub signature: <T::SignatureKey as SignatureKey>::PureAssembledSignatureType,
}

impl<T: NodeType> SignedServiceRecord<T> {
    pub fn encode(&self) -> Bytes {
        proto::SignedServiceRecord {
            record: self.record.clone(),
            signer: self.signer.to_bytes().into(),
            signature: bincode::serialize(&self.signature)
                .expect("a signature always encodes")
                .into(),
        }
        .encode_to_vec()
        .into()
    }

    /// The signed record encoded in `bytes`. Its record is checked by [`Self::verify`].
    pub fn decode(bytes: &[u8]) -> Result<Self, InvalidRecord> {
        if bytes.len() > MAX_SIGNED_RECORD_LEN {
            return Err(InvalidRecord::SignedTooLong);
        }
        let signed = proto::SignedServiceRecord::decode(bytes)?;
        let signer = T::SignatureKey::from_bytes(&signed.signer)
            .map_err(|err| InvalidRecord::Signer(err.to_string()))?;
        let signature = bincode::deserialize(&signed.signature)?;
        Ok(Self {
            record: signed.record,
            signer,
            signature,
        })
    }

    /// Whether this record replaces `held`, a record of the same validator and epoch: it has a
    /// higher sequence number, or the same one and lower encoded bytes.
    pub fn replaces(&self, held: &Self) -> Result<bool, InvalidRecord> {
        let sequence = ServiceRecord::decode(&self.record)?.sequence;
        let held_sequence = ServiceRecord::decode(&held.record)?.sequence;
        Ok(match sequence.cmp(&held_sequence) {
            Ordering::Greater => true,
            Ordering::Less => false,
            Ordering::Equal => self.record < held.record,
        })
    }

    /// The record, if it is well formed and signed by its signer.
    pub fn verify(&self) -> Result<ServiceRecord, InvalidRecord> {
        let record = ServiceRecord::decode(&self.record)?;
        if !self
            .signer
            .validate(&self.signature, &signed_bytes(&self.record))
        {
            return Err(InvalidRecord::Signature);
        }
        Ok(record)
    }
}

/// What a validator signs for the encoded record `record`: a domain tag followed by the record.
fn signed_bytes(record: &[u8]) -> Vec<u8> {
    [DOMAIN, record].concat()
}

#[cfg(test)]
mod tests {
    use hotshot_example_types::node_types::TestTypes;
    use hotshot_types::signature_key::BLSPubKey;

    use super::*;

    fn record(url: &str) -> ServiceRecord {
        ServiceRecord {
            epoch: EpochNumber::new(3),
            api_url: url.parse().unwrap(),
            sequence: 1,
            api_key: Some(ApiKey::Ed25519([7; 32])),
        }
    }

    fn sign(record: &ServiceRecord) -> SignedServiceRecord<TestTypes> {
        let (public, private) = BLSPubKey::generated_from_seed_indexed([0; 32], 0);
        record.sign::<TestTypes>(public, &private).unwrap()
    }

    /// Signs `bytes` as an encoded record, whatever they hold.
    fn sign_bytes(bytes: Vec<u8>) -> SignedServiceRecord<TestTypes> {
        let (public, private) = BLSPubKey::generated_from_seed_indexed([0; 32], 0);
        let signature = BLSPubKey::sign(&private, &signed_bytes(&bytes), public.scheme()).unwrap();
        SignedServiceRecord {
            record: bytes.into(),
            signer: public,
            signature,
        }
    }

    /// A later version of the record, with a field and a kind of key this one does not know.
    #[derive(Clone, PartialEq, prost::Message)]
    struct LaterRecord {
        #[prost(uint64, tag = "1")]
        epoch: u64,
        #[prost(string, tag = "2")]
        api_url: String,
        #[prost(uint64, tag = "3")]
        sequence: u64,
        #[prost(bytes = "vec", optional, tag = "5")]
        other_key: Option<Vec<u8>>,
        #[prost(string, tag = "99")]
        note: String,
    }

    #[test]
    fn a_signed_record_verifies_after_encoding() {
        let record = record("https://api.example.com/v1");
        let signed = sign(&record);
        let decoded = SignedServiceRecord::<TestTypes>::decode(&signed.encode()).unwrap();
        assert_eq!(decoded, signed);
        assert_eq!(decoded.verify().unwrap(), record);
    }

    /// A reader verifies a record with fields it does not know, and reads a key of a kind it does
    /// not know as none.
    #[test]
    fn unknown_fields_are_skipped() {
        let later = LaterRecord {
            epoch: 3,
            api_url: "https://a.example/".into(),
            sequence: 2,
            other_key: Some(vec![1; 48]),
            note: "from a later version".into(),
        };
        let record = sign_bytes(later.encode_to_vec()).verify().unwrap();
        assert_eq!(record.sequence, 2);
        assert_eq!(record.api_key, None);
    }

    #[test]
    fn only_http_urls_within_the_limit_are_valid() {
        assert!(sign(&record("http://a.example/")).verify().is_ok());
        assert!(matches!(
            sign(&record("ftp://a.example/")).verify(),
            Err(InvalidRecord::Scheme(_))
        ));
        let long = format!("https://a.example/{}", "x".repeat(MAX_API_URL_LEN));
        assert!(matches!(
            sign(&record(&long)).verify(),
            Err(InvalidRecord::UrlTooLong)
        ));
    }

    /// A higher sequence number replaces a lower one, and of equal ones the lower bytes win, so
    /// every node keeps the same record whatever order it gets them in.
    #[test]
    fn replacing_is_deterministic() {
        let mut first = record("https://a.example/");
        let older = sign(&first);
        first.sequence = 2;
        let newer = sign(&first);
        assert!(newer.replaces(&older).unwrap());
        assert!(!older.replaces(&newer).unwrap());

        first.api_url = "https://b.example/".parse().unwrap();
        let rival = sign(&first);
        let (lower, higher) = match rival.record < newer.record {
            true => (&rival, &newer),
            false => (&newer, &rival),
        };
        assert!(lower.replaces(higher).unwrap());
        assert!(!higher.replaces(lower).unwrap());
        assert!(!lower.replaces(lower).unwrap());
    }

    #[test]
    fn malformed_signed_records_are_invalid() {
        let signed = sign(&record("https://a.example/"));
        let mut bad_signer = proto::SignedServiceRecord::decode(signed.encode().as_ref()).unwrap();
        bad_signer.signer = vec![1, 2, 3].into();
        assert!(matches!(
            SignedServiceRecord::<TestTypes>::decode(&bad_signer.encode_to_vec()),
            Err(InvalidRecord::Signer(_))
        ));
        let mut bad_signature =
            proto::SignedServiceRecord::decode(signed.encode().as_ref()).unwrap();
        bad_signature.signature = vec![1, 2, 3].into();
        assert!(matches!(
            SignedServiceRecord::<TestTypes>::decode(&bad_signature.encode_to_vec()),
            Err(InvalidRecord::UndecodableSignature(_))
        ));
        assert!(matches!(
            SignedServiceRecord::<TestTypes>::decode(&vec![0; MAX_SIGNED_RECORD_LEN + 1]),
            Err(InvalidRecord::SignedTooLong)
        ));
    }

    /// The URL limit applies to the URL as encoded, which parsing can shorten.
    #[test]
    fn the_url_limit_is_on_the_encoded_url() {
        let padded = proto::ServiceRecord {
            api_url: format!(
                "https://a.example/{}",
                "x/..".repeat(MAX_API_URL_LEN / 4 + 100)
            ),
            ..Default::default()
        };
        assert!(matches!(
            ServiceRecord::decode(&padded.encode_to_vec()),
            Err(InvalidRecord::UrlTooLong)
        ));
    }

    /// The record limit counts fields a reader does not know.
    #[test]
    fn the_record_limit_counts_unknown_fields() {
        let later = LaterRecord {
            epoch: 3,
            api_url: "https://a.example/".into(),
            sequence: 1,
            other_key: None,
            note: "x".repeat(MAX_RECORD_LEN),
        };
        assert!(matches!(
            sign_bytes(later.encode_to_vec()).verify(),
            Err(InvalidRecord::TooLong)
        ));
    }

    #[test]
    fn malformed_records_are_invalid() {
        let unparsable = proto::ServiceRecord {
            api_url: "not a url".into(),
            ..Default::default()
        };
        assert!(matches!(
            sign_bytes(unparsable.encode_to_vec()).verify(),
            Err(InvalidRecord::Url(_))
        ));
        let short_key = proto::ServiceRecord {
            api_url: "https://a.example/".into(),
            api_key: Some(ProtoApiKey::Ed25519(Bytes::from_static(&[1; 31]))),
            ..Default::default()
        };
        assert!(matches!(
            sign_bytes(short_key.encode_to_vec()).verify(),
            Err(InvalidRecord::KeyLength(31))
        ));
        assert!(matches!(
            sign_bytes(vec![0xff; 4]).verify(),
            Err(InvalidRecord::Undecodable(_))
        ));
    }

    #[test]
    fn changed_bytes_fail_the_signature() {
        let mut signed = sign(&record("https://a.example/"));
        let mut changed = proto::ServiceRecord::decode(signed.record.as_ref()).unwrap();
        changed.sequence += 1;
        signed.record = changed.encode_to_vec().into();
        assert!(matches!(signed.verify(), Err(InvalidRecord::Signature)));
    }
}
