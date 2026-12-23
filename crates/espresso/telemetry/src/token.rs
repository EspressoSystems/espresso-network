use std::{
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, anyhow};
use ark_serialize::{CanonicalDeserialize, CanonicalSerialize};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use hotshot_types::slh_dsa::{
    ConsensusParameterSet, ParameterSet, SlhDsaPrivKey, SlhDsaPubKey, SlhDsaSignature,
};
use jf_signature::{
    SignatureScheme,
    bls_over_bn254::{BLSOverBN254CurveSignatureScheme, SignKey, Signature, VerKey},
};
use serde::{Deserialize, Serialize};
use tagged_base64::TaggedBase64;
use thiserror::Error;

// Without the `openssl` feature of hotshot-types no SLH-DSA token is signed, and one is verified
// by another implementation than the node's (doc/cargo-features.md).
const _: () = assert!(hotshot_types::slh_dsa::SUPPORTED);

#[derive(Debug, Error)]
pub enum TokenParseError {
    #[error("invalid JWT format, expected header.payload.signature")]
    InvalidFormat,
    #[error("unsupported JWT: alg={alg}, typ={typ}")]
    UnsupportedAlgorithm { alg: String, typ: String },
    #[error("invalid header: {0}")]
    InvalidHeader(String),
    #[error("invalid payload: {0}")]
    InvalidPayload(String),
    #[error("invalid signature: {0}")]
    InvalidSignature(String),
}

#[derive(Debug, Error)]
pub enum TokenVerifyError {
    #[error("signature verification failed")]
    InvalidSignature,
    #[error("token timestamp is in the future")]
    FutureTimestamp,
    #[error("token expired: age {age}s exceeds max {max_age}s")]
    Expired { age: u64, max_age: u64 },
    #[error("system clock error: {0}")]
    SystemClock(String),
}

/// The secret a token is signed with. The token names its node by the public key of this secret.
#[derive(Clone, Copy)]
pub enum SigningKey<'a> {
    Bls(&'a SignKey),
    SlhDsa(&'a SlhDsaPrivKey),
    /// Both keys of one node. The token names the node by its SLH-DSA key and proves the BLS key
    /// too, for a verifier that knows the node by only one of them.
    Both {
        bls: &'a SignKey,
        slh_dsa: &'a SlhDsaPrivKey,
    },
}

impl<'a> SigningKey<'a> {
    /// The key a node signs its token with: both keys once it holds an SLH-DSA secret, and its
    /// BLS key until then.
    pub fn for_node(bls: &'a SignKey, slh_dsa: Option<&'a SlhDsaPrivKey>) -> Self {
        match slh_dsa {
            Some(slh_dsa) => Self::Both { bls, slh_dsa },
            None => Self::Bls(bls),
        }
    }
}

impl<'a> From<&'a SignKey> for SigningKey<'a> {
    fn from(key: &'a SignKey) -> Self {
        Self::Bls(key)
    }
}

impl<'a> From<&'a SlhDsaPrivKey> for SigningKey<'a> {
    fn from(key: &'a SlhDsaPrivKey) -> Self {
        Self::SlhDsa(key)
    }
}

/// JWT header. `alg` names the scheme of the signature and of the key in `sub`.
#[derive(Serialize, Deserialize)]
struct Header {
    alg: String,
    typ: String,
}

/// JWT payload with standard claims.
#[derive(Serialize, Deserialize)]
struct Payload {
    sub: String,
    iat: u64,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    node_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    company_name: Option<String>,
    /// The BLS key of a token signed with both keys, whose `sub` is the SLH-DSA key.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    bls_key: Option<String>,
}

/// Parsed but unverified JWT token, signed with a BLS key, an SLH-DSA key, or both.
pub struct UnauthenticatedToken {
    payload: Payload,
    signing_input: String,
    proof: Proof,
}

impl UnauthenticatedToken {
    pub fn pubkey_str(&self) -> &str {
        &self.payload.sub
    }

    /// The key an instance id is built from: the BLS key for as long as the token is signed with
    /// it, so the id of a node does not change when it loads an SLH-DSA secret.
    pub(crate) fn instance_key(&self) -> &str {
        self.payload.bls_key.as_deref().unwrap_or(&self.payload.sub)
    }

    pub fn iat(&self) -> u64 {
        self.payload.iat
    }

    pub fn node_name(&self) -> Option<&str> {
        self.payload.node_name.as_deref()
    }

    pub fn company_name(&self) -> Option<&str> {
        self.payload.company_name.as_deref()
    }
}

/// A token whose signature and timestamp have been verified.
/// Only constructable via `UnauthenticatedToken::verify`.
#[derive(Debug)]
pub struct Token {
    pubkey_str: String,
    bls_key: Option<String>,
    slh_dsa_key: Option<String>,
    node_name: Option<String>,
    company_name: Option<String>,
}

impl Token {
    /// The key the token names its node by: the SLH-DSA key when it was signed with one.
    ///
    /// A verifier that admits a token signed with both keys by its [`bls_key`](Self::bls_key)
    /// has not checked this key against anything. The holder of that BLS key can sign under any
    /// number of SLH-DSA keys, so such a verifier counts a rate limit, and names the node, by
    /// the BLS key.
    pub fn pubkey_str(&self) -> &str {
        &self.pubkey_str
    }

    /// The BLS key the node signed the token with, if it signed with one.
    pub fn bls_key(&self) -> Option<&str> {
        self.bls_key.as_deref()
    }

    /// The SLH-DSA key the node signed the token with, if it signed with one.
    pub fn slh_dsa_key(&self) -> Option<&str> {
        self.slh_dsa_key.as_deref()
    }

    pub fn node_name(&self) -> Option<&str> {
        self.node_name.as_deref()
    }

    pub fn company_name(&self) -> Option<&str> {
        self.company_name.as_deref()
    }
}

impl UnauthenticatedToken {
    /// Generate a JWT: sign the current timestamp with `signing_key`.
    pub fn generate<'a>(signing_key: impl Into<SigningKey<'a>>) -> anyhow::Result<Self> {
        Self::generate_with(signing_key, None, None)
    }

    /// Generate a JWT with optional `node_name` and `company_name` claims.
    pub fn generate_with<'a>(
        signing_key: impl Into<SigningKey<'a>>,
        node_name: Option<&str>,
        company_name: Option<&str>,
    ) -> anyhow::Result<Self> {
        let signing_key = signing_key.into();
        let iat = now_unix_secs()?;

        let header = Header {
            alg: signing_key.algorithm().name(),
            typ: TYP.to_string(),
        };
        let payload = Payload {
            sub: signing_key.public_key(),
            iat,
            node_name: node_name.map(str::to_owned),
            company_name: company_name.map(str::to_owned),
            bls_key: signing_key.bls_key_claim(),
        };

        let signing_input = format!(
            "{}.{}",
            B64.encode(serde_json::to_vec(&header)?),
            B64.encode(serde_json::to_vec(&payload)?)
        );

        let proof = signing_key.sign(signing_input.as_bytes())?;

        Ok(Self {
            payload,
            signing_input,
            proof,
        })
    }

    /// Parse a JWT string (header.payload.signature).
    pub fn parse(s: &str) -> Result<Self, TokenParseError> {
        let parts: Vec<&str> = s.splitn(3, '.').collect();
        if parts.len() != 3 {
            return Err(TokenParseError::InvalidFormat);
        }

        let header_bytes = B64
            .decode(parts[0])
            .map_err(|e| TokenParseError::InvalidHeader(e.to_string()))?;
        let header: Header = serde_json::from_slice(&header_bytes)
            .map_err(|e| TokenParseError::InvalidHeader(e.to_string()))?;
        let Some(algorithm) = Algorithm::from_name(&header.alg).filter(|_| header.typ == TYP)
        else {
            return Err(TokenParseError::UnsupportedAlgorithm {
                alg: header.alg,
                typ: header.typ,
            });
        };

        let payload_bytes = B64
            .decode(parts[1])
            .map_err(|e| TokenParseError::InvalidPayload(e.to_string()))?;
        let payload: Payload = serde_json::from_slice(&payload_bytes)
            .map_err(|e| TokenParseError::InvalidPayload(e.to_string()))?;

        let proof = Proof::parse(algorithm, &payload, parts[2])?;

        let signing_input = format!("{}.{}", parts[0], parts[1]);

        Ok(Self {
            payload,
            signing_input,
            proof,
        })
    }

    /// Encode as JWT string (header.payload.signature).
    pub fn encode(&self) -> String {
        format!(
            "{}.{}",
            self.signing_input,
            B64.encode(self.proof.signature_bytes())
        )
    }

    /// Verify signature and timestamp, returning an authenticated Token on success.
    pub fn verify(self, max_age_secs: u64) -> Result<Token, TokenVerifyError> {
        if !self.proof.verifies(self.signing_input.as_bytes()) {
            return Err(TokenVerifyError::InvalidSignature);
        }

        let now = now_unix_secs().map_err(|e| TokenVerifyError::SystemClock(e.to_string()))?;
        if self.payload.iat > now + 60 {
            return Err(TokenVerifyError::FutureTimestamp);
        }
        let age = now.saturating_sub(self.payload.iat);
        if age > max_age_secs {
            return Err(TokenVerifyError::Expired {
                age,
                max_age: max_age_secs,
            });
        }

        let sub = || Some(self.payload.sub.clone());
        let (bls_key, slh_dsa_key) = match &self.proof {
            Proof::Bls { .. } => (sub(), None),
            Proof::SlhDsa { .. } => (None, sub()),
            Proof::Both { .. } => (self.payload.bls_key.clone(), sub()),
        };

        Ok(Token {
            bls_key,
            slh_dsa_key,
            pubkey_str: self.payload.sub,
            node_name: self.payload.node_name,
            company_name: self.payload.company_name,
        })
    }
}

pub fn parse_bls_signing_key(s: &str) -> anyhow::Result<SignKey> {
    let tb = TaggedBase64::parse(s.trim()).context("invalid tagged-base64")?;
    let key: SignKey = tb
        .try_into()
        .map_err(|_| anyhow!("failed to convert tagged-base64 to SignKey"))?;
    Ok(key)
}

pub fn load_bls_signing_key(path: &Path) -> anyhow::Result<SignKey> {
    let contents = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read BLS key file: {}", path.display()))?;
    let key_str = contents
        .lines()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| anyhow!("BLS key file is empty"))?;
    parse_bls_signing_key(key_str)
}

const TYP: &str = "JWT";

const BLS_ALG: &str = "BLS-BN254";

/// The `alg` of a token signed with SLH-DSA: the FIPS 205 name of the consensus parameter set. A
/// token signed under another set carries another name, and is refused as unsupported.
const SLH_DSA_ALG: &str = match ConsensusParameterSet::NAME.to_str() {
    Ok(name) => name,
    Err(_) => panic!("a parameter set name is ASCII"),
};

/// How a token is signed: the `alg` of its header.
#[derive(Clone, Copy)]
enum Algorithm {
    BlsBn254,
    SlhDsa,
    /// Both signatures of the same input, the SLH-DSA one first.
    SlhDsaAndBls,
}

impl Algorithm {
    fn name(self) -> String {
        match self {
            Self::BlsBn254 => BLS_ALG.to_string(),
            Self::SlhDsa => SLH_DSA_ALG.to_string(),
            Self::SlhDsaAndBls => format!("{SLH_DSA_ALG}+{BLS_ALG}"),
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        [Self::BlsBn254, Self::SlhDsa, Self::SlhDsaAndBls]
            .into_iter()
            .find(|algorithm| algorithm.name() == name)
    }
}

/// A token's signatures with the keys that check them. One value holds both, so a signature
/// always has the key of its scheme.
// A token holds one and tokens are not collected, so the larger BLS key is not boxed.
#[allow(clippy::large_enum_variant)]
enum Proof {
    Bls {
        key: VerKey,
        signature: Signature,
    },
    SlhDsa {
        key: SlhDsaPubKey,
        signature: SlhDsaSignature,
    },
    Both {
        slh_dsa_key: SlhDsaPubKey,
        slh_dsa_signature: SlhDsaSignature,
        bls_key: VerKey,
        bls_signature: Signature,
    },
}

impl Proof {
    /// Reads the keys from a token's claims and the signatures from its last segment, in the
    /// schemes `algorithm` names. Only a token signed with both keys has a `bls_key` claim.
    fn parse(
        algorithm: Algorithm,
        payload: &Payload,
        signature: &str,
    ) -> Result<Self, TokenParseError> {
        match (algorithm, &payload.bls_key) {
            (Algorithm::BlsBn254, None) => {
                let key = parse_bls_key(&payload.sub)?;
                let signature = parse_bls_signature(&decode_signature(signature)?)?;
                Ok(Self::Bls { key, signature })
            },
            (Algorithm::SlhDsa, None) => {
                let key = parse_slh_dsa_key(&payload.sub)?;
                let signature = parse_slh_dsa_signature(&decode_signature(signature)?)?;
                Ok(Self::SlhDsa { key, signature })
            },
            (Algorithm::SlhDsaAndBls, Some(bls_key)) => {
                let slh_dsa_key = parse_slh_dsa_key(&payload.sub)?;
                let bls_key = parse_bls_key(bls_key)?;
                let signatures = decode_signature(signature)?;
                let (slh_dsa_signature, bls_signature) = signatures
                    .split_at_checked(ConsensusParameterSet::SIGNATURE_LEN)
                    .ok_or_else(|| {
                        TokenParseError::InvalidSignature(
                            "shorter than an SLH-DSA signature".into(),
                        )
                    })?;
                Ok(Self::Both {
                    slh_dsa_key,
                    slh_dsa_signature: parse_slh_dsa_signature(slh_dsa_signature)?,
                    bls_key,
                    bls_signature: parse_bls_signature(bls_signature)?,
                })
            },
            (Algorithm::SlhDsaAndBls, None) => Err(TokenParseError::InvalidPayload(
                "a token signed with both keys names its BLS key in `bls_key`".into(),
            )),
            (Algorithm::BlsBn254 | Algorithm::SlhDsa, Some(_)) => {
                Err(TokenParseError::InvalidPayload(
                    "only a token signed with both keys has a `bls_key`".into(),
                ))
            },
        }
    }

    fn signature_bytes(&self) -> Vec<u8> {
        match self {
            Self::Bls { signature, .. } => bls_signature_bytes(signature),
            Self::SlhDsa { signature, .. } => signature.as_bytes().to_vec(),
            Self::Both {
                slh_dsa_signature,
                bls_signature,
                ..
            } => [
                slh_dsa_signature.as_bytes(),
                &bls_signature_bytes(bls_signature),
            ]
            .concat(),
        }
    }

    fn verifies(&self, message: &[u8]) -> bool {
        match self {
            Self::Bls { key, signature } => bls_verifies(key, message, signature),
            Self::SlhDsa { key, signature } => key.verify(message, signature).is_ok(),
            Self::Both {
                slh_dsa_key,
                slh_dsa_signature,
                bls_key,
                bls_signature,
            } => {
                slh_dsa_key.verify(message, slh_dsa_signature).is_ok()
                    && bls_verifies(bls_key, message, bls_signature)
            },
        }
    }
}

impl SigningKey<'_> {
    fn algorithm(&self) -> Algorithm {
        match self {
            Self::Bls(_) => Algorithm::BlsBn254,
            Self::SlhDsa(_) => Algorithm::SlhDsa,
            Self::Both { .. } => Algorithm::SlhDsaAndBls,
        }
    }

    /// The public key in its tagged form, which is the token's `sub`.
    fn public_key(&self) -> String {
        match self {
            Self::Bls(key) => bls_public_key(key),
            Self::SlhDsa(key) | Self::Both { slh_dsa: key, .. } => key.public_key().to_string(),
        }
    }

    fn bls_key_claim(&self) -> Option<String> {
        match self {
            Self::Both { bls, .. } => Some(bls_public_key(bls)),
            Self::Bls(_) | Self::SlhDsa(_) => None,
        }
    }

    fn sign(&self, message: &[u8]) -> anyhow::Result<Proof> {
        match self {
            Self::Bls(key) => Ok(Proof::Bls {
                key: VerKey::from(*key),
                signature: bls_sign(key, message)?,
            }),
            Self::SlhDsa(key) => Ok(Proof::SlhDsa {
                key: key.public_key(),
                signature: key.sign(message)?,
            }),
            Self::Both { bls, slh_dsa } => Ok(Proof::Both {
                slh_dsa_key: slh_dsa.public_key(),
                slh_dsa_signature: slh_dsa.sign(message)?,
                bls_key: VerKey::from(*bls),
                bls_signature: bls_sign(bls, message)?,
            }),
        }
    }
}

fn bls_public_key(key: &SignKey) -> String {
    TaggedBase64::from(&VerKey::from(key)).to_string()
}

fn bls_sign(key: &SignKey, message: &[u8]) -> anyhow::Result<Signature> {
    Ok(BLSOverBN254CurveSignatureScheme::sign(
        &(),
        key,
        message,
        &mut rand::thread_rng(),
    )?)
}

fn bls_verifies(key: &VerKey, message: &[u8], signature: &Signature) -> bool {
    BLSOverBN254CurveSignatureScheme::verify(&(), key, message, signature).is_ok()
}

fn bls_signature_bytes(signature: &Signature) -> Vec<u8> {
    let mut bytes = Vec::new();
    signature
        .serialize_compressed(&mut bytes)
        .expect("signature serialization should not fail");
    bytes
}

/// The decoder ignores bytes after the key, so any other text for the same key is refused here. A
/// verifier can then compare a token's key with a known one, and count by it, as text.
fn parse_bls_key(tagged: &str) -> Result<VerKey, TokenParseError> {
    let invalid = || TokenParseError::InvalidPayload("invalid BLS public key".into());
    let key: VerKey = TaggedBase64::parse(tagged)
        .map_err(|e| TokenParseError::InvalidPayload(e.to_string()))?
        .try_into()
        .map_err(|_| invalid())?;
    if TaggedBase64::from(&key).to_string() != tagged {
        return Err(invalid());
    }
    Ok(key)
}

/// The decoder ignores bytes after the signature, so they are refused here. With them, anyone
/// could write one signed token as many texts.
fn parse_bls_signature(bytes: &[u8]) -> Result<Signature, TokenParseError> {
    let mut unread = bytes;
    let signature = Signature::deserialize_compressed(&mut unread)
        .map_err(|e| TokenParseError::InvalidSignature(e.to_string()))?;
    if !unread.is_empty() {
        return Err(TokenParseError::InvalidSignature(
            "bytes after the BLS signature".into(),
        ));
    }
    Ok(signature)
}

fn parse_slh_dsa_key(tagged: &str) -> Result<SlhDsaPubKey, TokenParseError> {
    let tagged =
        TaggedBase64::parse(tagged).map_err(|e| TokenParseError::InvalidPayload(e.to_string()))?;
    SlhDsaPubKey::try_from(&tagged).map_err(|e| TokenParseError::InvalidPayload(e.to_string()))
}

fn parse_slh_dsa_signature(bytes: &[u8]) -> Result<SlhDsaSignature, TokenParseError> {
    SlhDsaSignature::try_from(bytes).map_err(|e| TokenParseError::InvalidSignature(e.to_string()))
}

fn decode_signature(segment: &str) -> Result<Vec<u8>, TokenParseError> {
    B64.decode(segment)
        .map_err(|e| TokenParseError::InvalidSignature(e.to_string()))
}

fn now_unix_secs() -> anyhow::Result<u64> {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| anyhow::anyhow!("system clock is before UNIX_EPOCH: {e}"))?;
    Ok(d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gen_signing_key() -> SignKey {
        BLSOverBN254CurveSignatureScheme::key_gen(&(), &mut rand::thread_rng())
            .unwrap()
            .0
    }

    #[test]
    fn roundtrip_encode_parse() {
        let sk = gen_signing_key();
        let token = UnauthenticatedToken::generate(&sk).unwrap();
        let encoded = token.encode();

        assert_eq!(encoded.matches('.').count(), 2);

        let parsed = UnauthenticatedToken::parse(&encoded).unwrap();
        let authed = parsed.verify(60).unwrap();
        assert!(!authed.pubkey_str().is_empty());
    }

    #[test]
    fn jwt_header_contains_alg() {
        let sk = gen_signing_key();
        let token = UnauthenticatedToken::generate(&sk).unwrap();
        let encoded = token.encode();
        let header_b64 = encoded.split('.').next().unwrap();
        let header_json = B64.decode(header_b64).unwrap();
        let header: serde_json::Value = serde_json::from_slice(&header_json).unwrap();
        assert_eq!(header["alg"], "BLS-BN254");
        assert_eq!(header["typ"], "JWT");
    }

    #[test]
    fn verify_valid_token() {
        let sk = gen_signing_key();
        let token = UnauthenticatedToken::generate(&sk).unwrap();
        token.verify(60).unwrap();
    }

    fn sign_jwt(sk: &SignKey, iat: u64) -> String {
        let pubkey_str = TaggedBase64::from(&VerKey::from(sk)).to_string();
        let header = Header {
            alg: "BLS-BN254".into(),
            typ: "JWT".into(),
        };
        let payload = Payload {
            sub: pubkey_str,
            iat,
            node_name: None,
            company_name: None,
            bls_key: None,
        };
        let signing_input = format!(
            "{}.{}",
            B64.encode(serde_json::to_vec(&header).unwrap()),
            B64.encode(serde_json::to_vec(&payload).unwrap())
        );
        let sig = BLSOverBN254CurveSignatureScheme::sign(
            &(),
            sk,
            signing_input.as_bytes(),
            &mut rand::thread_rng(),
        )
        .unwrap();
        let mut sig_bytes = Vec::new();
        sig.serialize_compressed(&mut sig_bytes).unwrap();
        format!("{}.{}", signing_input, B64.encode(&sig_bytes))
    }

    #[test]
    fn verify_expired_token() {
        let sk = gen_signing_key();
        let jwt = sign_jwt(&sk, 1000);
        let err = UnauthenticatedToken::parse(&jwt)
            .unwrap()
            .verify(60)
            .unwrap_err();
        assert!(matches!(err, TokenVerifyError::Expired { .. }));
    }

    #[test]
    fn verify_future_dated_token() {
        let sk = gen_signing_key();
        let jwt = sign_jwt(&sk, now_unix_secs().unwrap() + 10000);
        let err = UnauthenticatedToken::parse(&jwt)
            .unwrap()
            .verify(86400)
            .unwrap_err();
        assert!(matches!(err, TokenVerifyError::FutureTimestamp));
    }

    fn gen_slh_dsa_key() -> SlhDsaPrivKey {
        SlhDsaPrivKey::generate().unwrap()
    }

    fn bls_pubkey_str(sk: &SignKey) -> String {
        TaggedBase64::from(&VerKey::from(sk)).to_string()
    }

    /// Another text for the public key of `sk`: its bytes and one more, under a valid checksum.
    fn bls_pubkey_with_trailing_byte(sk: &SignKey) -> String {
        let key = TaggedBase64::from(&VerKey::from(sk));
        let padded = [key.as_ref(), &[0]].concat();
        TaggedBase64::new(&key.tag(), &padded).unwrap().to_string()
    }

    /// The signature bytes of an encoded token.
    fn signature_of(encoded: &str) -> Vec<u8> {
        B64.decode(encoded.rsplit('.').next().unwrap()).unwrap()
    }

    /// A token string that claims `sub` under `alg` and carries `signature`.
    fn forge(alg: &str, typ: &str, sub: String, signature: &[u8]) -> String {
        let input = signing_input(alg, typ, &claims(sub, None));
        format!("{input}.{}", B64.encode(signature))
    }

    fn claims(sub: String, bls_key: Option<String>) -> Payload {
        Payload {
            sub,
            iat: now_unix_secs().unwrap(),
            node_name: None,
            company_name: None,
            bls_key,
        }
    }

    /// The first two segments of a token, which its signatures cover.
    fn signing_input(alg: &str, typ: &str, payload: &Payload) -> String {
        let header = Header {
            alg: alg.into(),
            typ: typ.into(),
        };
        format!(
            "{}.{}",
            B64.encode(serde_json::to_vec(&header).unwrap()),
            B64.encode(serde_json::to_vec(payload).unwrap())
        )
    }

    fn both_alg() -> String {
        Algorithm::SlhDsaAndBls.name()
    }

    /// A token under the both-key `alg` with the given claims, signed by `slh_dsa` and `bls`
    /// whichever keys the claims name.
    fn forge_both(payload: &Payload, slh_dsa: &SlhDsaPrivKey, bls: &SignKey) -> String {
        let input = signing_input(&both_alg(), TYP, payload);
        let signatures = [
            slh_dsa.sign(input.as_bytes()).unwrap().as_bytes(),
            &bls_signature_bytes(&bls_sign(bls, input.as_bytes()).unwrap()),
        ]
        .concat();
        format!("{input}.{}", B64.encode(signatures))
    }

    #[test]
    fn token_signed_with_both_keys_round_trips() {
        let (bls, slh_dsa) = (gen_signing_key(), gen_slh_dsa_key());
        let key = SigningKey::Both {
            bls: &bls,
            slh_dsa: &slh_dsa,
        };
        let encoded = UnauthenticatedToken::generate_with(key, Some("node-01"), Some("acme"))
            .unwrap()
            .encode();

        let header = B64.decode(encoded.split('.').next().unwrap()).unwrap();
        let header: serde_json::Value = serde_json::from_slice(&header).unwrap();
        assert_eq!(header["alg"], format!("{SLH_DSA_ALG}+BLS-BN254"));

        let authed = authenticate(&encoded).unwrap();
        let slh_dsa_key = slh_dsa.public_key().to_string();
        assert_eq!(authed.pubkey_str(), slh_dsa_key);
        assert_eq!(authed.slh_dsa_key(), Some(slh_dsa_key.as_str()));
        assert_eq!(authed.bls_key(), Some(bls_pubkey_str(&bls).as_str()));
        assert_eq!(authed.node_name(), Some("node-01"));
        assert_eq!(authed.company_name(), Some("acme"));
    }

    #[test]
    fn a_node_signs_with_every_key_it_holds() {
        let (bls, slh_dsa) = (gen_signing_key(), gen_slh_dsa_key());

        let token = UnauthenticatedToken::generate(SigningKey::for_node(&bls, None)).unwrap();
        assert_eq!(token.instance_key(), bls_pubkey_str(&bls));
        let authed = token.verify(60).unwrap();
        assert_eq!(authed.bls_key(), Some(bls_pubkey_str(&bls).as_str()));
        assert_eq!(authed.slh_dsa_key(), None);

        let token =
            UnauthenticatedToken::generate(SigningKey::for_node(&bls, Some(&slh_dsa))).unwrap();
        assert_eq!(token.instance_key(), bls_pubkey_str(&bls));
        let authed = token.verify(60).unwrap();
        assert_eq!(authed.bls_key(), Some(bls_pubkey_str(&bls).as_str()));
        assert_eq!(
            authed.slh_dsa_key(),
            Some(slh_dsa.public_key().to_string().as_str())
        );
    }

    #[test]
    fn token_signed_with_one_key_reports_only_that_key() {
        let (bls, slh_dsa) = (gen_signing_key(), gen_slh_dsa_key());

        let authed = authenticate(&UnauthenticatedToken::generate(&bls).unwrap().encode()).unwrap();
        assert_eq!(authed.bls_key(), Some(authed.pubkey_str()));
        assert_eq!(authed.slh_dsa_key(), None);

        let authed =
            authenticate(&UnauthenticatedToken::generate(&slh_dsa).unwrap().encode()).unwrap();
        assert_eq!(authed.slh_dsa_key(), Some(authed.pubkey_str()));
        assert_eq!(authed.bls_key(), None);
    }

    #[test]
    fn both_key_token_must_be_signed_by_each_key_it_names() {
        let (bls, other_bls) = (gen_signing_key(), gen_signing_key());
        let (slh_dsa, other_slh_dsa) = (gen_slh_dsa_key(), gen_slh_dsa_key());
        let payload = claims(slh_dsa.public_key().to_string(), Some(bls_pubkey_str(&bls)));

        authenticate(&forge_both(&payload, &slh_dsa, &bls)).unwrap();
        for forged in [
            forge_both(&payload, &slh_dsa, &other_bls),
            forge_both(&payload, &other_slh_dsa, &bls),
        ] {
            let err = UnauthenticatedToken::parse(&forged)
                .unwrap()
                .verify(60)
                .unwrap_err();
            assert!(matches!(err, TokenVerifyError::InvalidSignature));
        }
    }

    #[test]
    fn bls_key_claim_must_match_the_alg() {
        let (bls, slh_dsa) = (gen_signing_key(), gen_slh_dsa_key());
        let slh_dsa_key = || slh_dsa.public_key().to_string();
        let bls_key = || bls_pubkey_str(&bls);
        let signature = |alg: &str, payload: &Payload, key: SigningKey| {
            let input = signing_input(alg, TYP, payload);
            let signature = key.sign(input.as_bytes()).unwrap().signature_bytes();
            format!("{input}.{}", B64.encode(signature))
        };

        let unnamed = claims(slh_dsa_key(), None);
        let named_under_slh_dsa = claims(slh_dsa_key(), Some(bls_key()));
        let named_under_bls = claims(bls_key(), Some(bls_key()));
        for forged in [
            forge_both(&unnamed, &slh_dsa, &bls),
            signature(SLH_DSA_ALG, &named_under_slh_dsa, (&slh_dsa).into()),
            signature(BLS_ALG, &named_under_bls, (&bls).into()),
        ] {
            assert!(matches!(
                UnauthenticatedToken::parse(&forged),
                Err(TokenParseError::InvalidPayload(_))
            ));
        }
    }

    #[test]
    fn both_key_token_without_both_signatures_is_rejected() {
        let (bls, slh_dsa) = (gen_signing_key(), gen_slh_dsa_key());
        let payload = claims(slh_dsa.public_key().to_string(), Some(bls_pubkey_str(&bls)));
        let input = signing_input(&both_alg(), TYP, &payload);
        let slh_dsa_signature = slh_dsa.sign(input.as_bytes()).unwrap();
        let bls_signature = bls_signature_bytes(&bls_sign(&bls, input.as_bytes()).unwrap());

        for signature in [slh_dsa_signature.as_bytes(), bls_signature.as_slice()] {
            assert!(matches!(
                UnauthenticatedToken::parse(&format!("{input}.{}", B64.encode(signature))),
                Err(TokenParseError::InvalidSignature(_))
            ));
        }
    }

    #[test]
    fn both_key_token_with_trailing_bytes_is_rejected() {
        let (bls, slh_dsa) = (gen_signing_key(), gen_slh_dsa_key());
        let sub = slh_dsa.public_key().to_string();

        let payload = claims(sub.clone(), Some(bls_pubkey_str(&bls)));
        let token = forge_both(&payload, &slh_dsa, &bls);
        let (signing_input, _) = token.rsplit_once('.').unwrap();
        let padded = [signature_of(&token), vec![0]].concat();
        assert!(matches!(
            UnauthenticatedToken::parse(&format!("{signing_input}.{}", B64.encode(padded))),
            Err(TokenParseError::InvalidSignature(_))
        ));

        let payload = claims(sub, Some(bls_pubkey_with_trailing_byte(&bls)));
        assert!(matches!(
            UnauthenticatedToken::parse(&forge_both(&payload, &slh_dsa, &bls)),
            Err(TokenParseError::InvalidPayload(_))
        ));
    }

    fn authenticate(jwt: &str) -> anyhow::Result<Token> {
        Ok(UnauthenticatedToken::parse(jwt)?.verify(60)?)
    }

    #[test]
    fn slh_dsa_token_round_trips_with_claims() {
        let sk = gen_slh_dsa_key();
        let encoded = UnauthenticatedToken::generate_with(&sk, Some("node-01"), Some("acme"))
            .unwrap()
            .encode();

        let authed = authenticate(&encoded).unwrap();
        assert_eq!(authed.pubkey_str(), sk.public_key().to_string());
        assert_eq!(authed.node_name(), Some("node-01"));
        assert_eq!(authed.company_name(), Some("acme"));
    }

    #[test]
    fn slh_dsa_token_header_names_the_parameter_set() {
        let encoded = UnauthenticatedToken::generate(&gen_slh_dsa_key())
            .unwrap()
            .encode();
        let header = B64.decode(encoded.split('.').next().unwrap()).unwrap();
        let header: serde_json::Value = serde_json::from_slice(&header).unwrap();
        assert_eq!(header["alg"], ConsensusParameterSet::NAME.to_str().unwrap());
        assert_eq!(header["typ"], "JWT");
    }

    #[test]
    fn token_signed_by_another_key_fails_verification() {
        let (bls, other_bls) = (gen_signing_key(), gen_signing_key());
        let (slh_dsa, other_slh_dsa) = (gen_slh_dsa_key(), gen_slh_dsa_key());
        let bls_token = UnauthenticatedToken::generate(&bls).unwrap().encode();
        let slh_dsa_token = UnauthenticatedToken::generate(&slh_dsa).unwrap().encode();

        for forged in [
            forge(
                "BLS-BN254",
                TYP,
                bls_pubkey_str(&other_bls),
                &signature_of(&bls_token),
            ),
            forge(
                SLH_DSA_ALG,
                TYP,
                other_slh_dsa.public_key().to_string(),
                &signature_of(&slh_dsa_token),
            ),
        ] {
            let err = UnauthenticatedToken::parse(&forged)
                .unwrap()
                .verify(60)
                .unwrap_err();
            assert!(matches!(err, TokenVerifyError::InvalidSignature));
        }
    }

    #[test]
    fn token_with_altered_claims_fails_verification() {
        for encoded in [
            UnauthenticatedToken::generate_with(&gen_signing_key(), Some("node-01"), None),
            UnauthenticatedToken::generate_with(&gen_slh_dsa_key(), Some("node-01"), None),
        ]
        .map(|token| token.unwrap().encode())
        {
            let [header, payload, signature] =
                encoded.split('.').collect::<Vec<_>>().try_into().unwrap();
            let mut claims: Payload =
                serde_json::from_slice(&B64.decode(payload).unwrap()).unwrap();
            claims.node_name = Some("node-02".into());
            let altered = format!(
                "{header}.{}.{signature}",
                B64.encode(serde_json::to_vec(&claims).unwrap())
            );

            let err = UnauthenticatedToken::parse(&altered)
                .unwrap()
                .verify(60)
                .unwrap_err();
            assert!(matches!(err, TokenVerifyError::InvalidSignature));
        }
    }

    #[test]
    fn key_of_the_other_scheme_is_rejected() {
        let (bls, slh_dsa) = (gen_signing_key(), gen_slh_dsa_key());
        let bls_token = UnauthenticatedToken::generate(&bls).unwrap().encode();
        let slh_dsa_token = UnauthenticatedToken::generate(&slh_dsa).unwrap().encode();

        for forged in [
            forge(
                "BLS-BN254",
                TYP,
                slh_dsa.public_key().to_string(),
                &signature_of(&bls_token),
            ),
            forge(
                SLH_DSA_ALG,
                TYP,
                bls_pubkey_str(&bls),
                &signature_of(&slh_dsa_token),
            ),
        ] {
            assert!(matches!(
                UnauthenticatedToken::parse(&forged),
                Err(TokenParseError::InvalidPayload(_))
            ));
        }
    }

    #[test]
    fn signature_of_the_other_scheme_is_rejected() {
        let (bls, slh_dsa) = (gen_signing_key(), gen_slh_dsa_key());
        let bls_token = UnauthenticatedToken::generate(&bls).unwrap().encode();
        let slh_dsa_token = UnauthenticatedToken::generate(&slh_dsa).unwrap().encode();

        let short = forge(
            SLH_DSA_ALG,
            TYP,
            slh_dsa.public_key().to_string(),
            &signature_of(&bls_token),
        );
        assert!(matches!(
            UnauthenticatedToken::parse(&short),
            Err(TokenParseError::InvalidSignature(_))
        ));

        // Its start may decode as a curve point, and the bytes after it are refused.
        let long = forge(
            "BLS-BN254",
            TYP,
            bls_pubkey_str(&bls),
            &signature_of(&slh_dsa_token),
        );
        assert!(matches!(
            UnauthenticatedToken::parse(&long),
            Err(TokenParseError::InvalidSignature(_))
        ));
    }

    #[test]
    fn bls_signature_with_trailing_bytes_is_rejected() {
        let sk = gen_signing_key();
        let encoded = UnauthenticatedToken::generate(&sk).unwrap().encode();
        let (signing_input, _) = encoded.rsplit_once('.').unwrap();
        let padded = [signature_of(&encoded), vec![0]].concat();

        assert!(matches!(
            UnauthenticatedToken::parse(&format!("{signing_input}.{}", B64.encode(padded))),
            Err(TokenParseError::InvalidSignature(_))
        ));
    }

    #[test]
    fn bls_key_with_trailing_bytes_is_rejected() {
        let sk = gen_signing_key();
        let signature = signature_of(&UnauthenticatedToken::generate(&sk).unwrap().encode());
        let sub = bls_pubkey_with_trailing_byte(&sk);

        assert!(matches!(
            UnauthenticatedToken::parse(&forge("BLS-BN254", TYP, sub, &signature)),
            Err(TokenParseError::InvalidPayload(_))
        ));
    }

    #[test]
    fn unsupported_alg_or_typ_is_rejected() {
        let sk = gen_slh_dsa_key();
        let signature = signature_of(&UnauthenticatedToken::generate(&sk).unwrap().encode());
        let sub = || sk.public_key().to_string();

        for (alg, typ) in [
            ("none", TYP),
            ("SLH-DSA-SHAKE-256s", TYP),
            ("slh-dsa-sha2-128f", TYP),
            (SLH_DSA_ALG, "JWS"),
            ("BLS-BN254", "JWS"),
        ] {
            assert!(
                matches!(
                    UnauthenticatedToken::parse(&forge(alg, typ, sub(), &signature)),
                    Err(TokenParseError::UnsupportedAlgorithm { .. })
                ),
                "alg={alg} typ={typ}"
            );
        }
    }

    #[test]
    fn parse_invalid_format() {
        assert!(matches!(
            UnauthenticatedToken::parse("garbage"),
            Err(TokenParseError::InvalidFormat)
        ));
        assert!(matches!(
            UnauthenticatedToken::parse("only.two"),
            Err(TokenParseError::InvalidFormat)
        ));
    }

    #[test]
    fn generate_without_claims_payload_is_byte_compat() {
        // Decode the payload segment and check it has only `sub` + `iat`.
        // This proves omitted claims aren't serialized, so existing tokens
        // remain bytewise compatible.
        let sk = gen_signing_key();
        let token = UnauthenticatedToken::generate(&sk).unwrap();
        let encoded = token.encode();
        let payload_b64 = encoded.split('.').nth(1).unwrap();
        let payload_bytes = B64.decode(payload_b64).unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&payload_bytes).unwrap();
        let obj = payload.as_object().unwrap();
        assert_eq!(obj.len(), 2, "expected only sub+iat, got {obj:?}");
        assert!(obj.contains_key("sub"));
        assert!(obj.contains_key("iat"));
    }

    #[test]
    fn generate_with_both_claims_roundtrip() {
        let sk = gen_signing_key();
        let token =
            UnauthenticatedToken::generate_with(&sk, Some("node-01"), Some("acme")).unwrap();
        let encoded = token.encode();

        let parsed = UnauthenticatedToken::parse(&encoded).unwrap();
        let authed = parsed.verify(60).unwrap();
        assert_eq!(authed.node_name(), Some("node-01"));
        assert_eq!(authed.company_name(), Some("acme"));
    }

    #[test]
    fn generate_with_node_name_only() {
        let sk = gen_signing_key();
        let token = UnauthenticatedToken::generate_with(&sk, Some("node-42"), None).unwrap();
        let encoded = token.encode();

        let payload_b64 = encoded.split('.').nth(1).unwrap();
        let payload_bytes = B64.decode(payload_b64).unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&payload_bytes).unwrap();
        let obj = payload.as_object().unwrap();
        assert!(!obj.contains_key("company_name"));

        let authed = UnauthenticatedToken::parse(&encoded)
            .unwrap()
            .verify(60)
            .unwrap();
        assert_eq!(authed.node_name(), Some("node-42"));
        assert_eq!(authed.company_name(), None);
    }
}
