use alloy::{
    primitives::{Address, Bytes, FixedBytes},
    sol_types::SolValue,
};
use ark_bn254::G2Affine;
use ark_ec::{AffineRepr, CurveGroup as _};
use ark_ed_on_bn254::EdwardsConfig;
use ark_serialize::{CanonicalDeserialize, CanonicalSerialize};
use hotshot_types::{
    consensus_signature::ConsensusSignature,
    light_client::{StateKeyPair, StateSignature, StateVerKey, hash_bytes_to_field},
    signature_key::{BLSKeyPair, BLSPubKey, BLSSignature},
    slh_dsa::{
        self, ConsensusParameterSet, ParameterSet, SlhDsaPrivKey, SlhDsaPubKey, SlhDsaSignature,
    },
    traits::signature_key::SignatureKey,
};
use jf_signature::{
    bls_over_bn254,
    constants::{CS_ID_BLS_BN254, CS_ID_SCHNORR},
    schnorr,
};
use serde::{Deserialize, Serialize};

use crate::{
    field_to_u256,
    sol_types::{StakeTableV3, StakeTableV4, *},
    u256_to_field,
};

// Allows us to implement From on existing Bytes type
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateSignatureSol(pub Bytes);

/// An SLH-DSA public key as the stake table contract stores it: 32 raw bytes, not parsed.
///
/// `StakeTableV4` takes the key as a `bytes32`: every 128-bit SLH-DSA parameter set has a 32-byte
/// public key, and any 32 bytes are a well-formed key. JSON shows the key as a 0x hex string, like
/// other L1 values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SlhDsaKeyBytes(FixedBytes<32>);

impl SlhDsaKeyBytes {
    pub fn as_slice(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl From<[u8; 32]> for SlhDsaKeyBytes {
    fn from(bytes: [u8; 32]) -> Self {
        Self(FixedBytes(bytes))
    }
}

impl From<SlhDsaKeyBytes> for [u8; 32] {
    fn from(key: SlhDsaKeyBytes) -> Self {
        key.0.0
    }
}

/// The key as consensus names a validator by it.
impl From<SlhDsaKeyBytes> for SlhDsaPubKey {
    fn from(key: SlhDsaKeyBytes) -> Self {
        SlhDsaPubKey::try_from(key.as_slice())
            .expect("the contract's SLH-DSA keys have the length of a consensus key")
    }
}

// A consensus parameter set with another key length fails the build here rather than panicking in
// the `expect` above.
const _: () = assert!(
    ConsensusParameterSet::PUBLIC_KEY_LEN == 32,
    "the contract's SLH-DSA keys must have the length of a consensus key"
);

/// An Ed448 public key as a validator record carries it: the 57 bytes of RFC 8032, not parsed.
///
/// Like [`SlhDsaKeyBytes`] it holds no cryptographic code, so zkVM builds do not change. JSON shows
/// the key as a 0x hex string, like other L1 values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Ed448KeyBytes(FixedBytes<57>);

impl Ed448KeyBytes {
    pub fn as_slice(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl From<[u8; 57]> for Ed448KeyBytes {
    fn from(bytes: [u8; 57]) -> Self {
        Self(FixedBytes(bytes))
    }
}

impl From<Ed448KeyBytes> for [u8; 57] {
    fn from(key: Ed448KeyBytes) -> Self {
        key.0.0
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub enum StakeTableContractVersion {
    V1,
    V2,
    #[default]
    V3,
    V4,
}

fn version_from_major(major: u8) -> anyhow::Result<StakeTableContractVersion> {
    match major {
        1 => Ok(StakeTableContractVersion::V1),
        2 => Ok(StakeTableContractVersion::V2),
        3 => Ok(StakeTableContractVersion::V3),
        4 => Ok(StakeTableContractVersion::V4),
        _ => anyhow::bail!("Unsupported stake table contract version: {major}"),
    }
}

impl TryFrom<StakeTableV3::getVersionReturn> for StakeTableContractVersion {
    type Error = anyhow::Error;

    fn try_from(value: StakeTableV3::getVersionReturn) -> anyhow::Result<Self> {
        version_from_major(value.majorVersion)
    }
}

/// Fallible because Solidity accepts the all-zero G2 point `(0,0,0,0)` as
/// the identity and emits it in stake-table events, but arkworks'
/// `deserialize_uncompressed` runs an on-curve + subgroup check
/// (`ark-ec` `short_weierstrass::Affine::check`) that rejects it as not on
/// the curve. Callers must skip the offending L1 event rather than panic.
impl TryFrom<G2PointSol> for BLSPubKey {
    type Error = StakeTableSolError;

    fn try_from(value: G2PointSol) -> Result<Self, Self::Error> {
        let point: G2Affine = value.into();
        let mut bytes = vec![];
        point
            .into_group()
            .serialize_uncompressed(&mut bytes)
            .unwrap();
        Self::deserialize_uncompressed(&bytes[..]).map_err(|_| StakeTableSolError::InvalidBlsKey)
    }
}

impl From<BLSPubKey> for G2PointSol {
    fn from(value: BLSPubKey) -> Self {
        value.to_affine().into()
    }
}

impl TryFrom<EdOnBN254PointSol> for StateVerKey {
    type Error = StakeTableSolError;

    fn try_from(value: EdOnBN254PointSol) -> Result<Self, Self::Error> {
        // 1) Coordinates must be canonical field elements. `u256_to_field` silently
        // reduces mod p, so reject anything that isn't already its own reduced form.
        let x: ark_ed_on_bn254::Fq = u256_to_field(value.x);
        let y: ark_ed_on_bn254::Fq = u256_to_field(value.y);
        if field_to_u256(x) != value.x || field_to_u256(y) != value.y {
            return Err(StakeTableSolError::InvalidSchnorrKey);
        }
        // 2) on curve, 3) in the prime-order subgroup, 4) not the identity.
        let point = ark_ed_on_bn254::EdwardsAffine::new_unchecked(x, y);
        if point.is_zero()
            || !point.is_on_curve()
            || !point.is_in_correct_subgroup_assuming_on_curve()
        {
            return Err(StakeTableSolError::InvalidSchnorrKey);
        }
        Ok(Self::from(point))
    }
}

impl From<bls_over_bn254::Signature> for G1PointSol {
    fn from(sig: bls_over_bn254::Signature) -> Self {
        sig.sigma.into_affine().into()
    }
}

impl From<StateVerKey> for EdOnBN254PointSol {
    fn from(ver_key: StateVerKey) -> Self {
        ver_key.to_affine().into()
    }
}

impl From<StateSignature> for StateSignatureSol {
    fn from(sig: StateSignature) -> Self {
        let mut buf = vec![];
        sig.serialize_compressed(&mut buf).expect("serialize works");
        Self(buf.into())
    }
}

impl From<StateSignatureSol> for Bytes {
    fn from(sig_sol: StateSignatureSol) -> Self {
        sig_sol.0
    }
}

pub fn sign_address_bls(bls_key_pair: &BLSKeyPair, address: Address) -> bls_over_bn254::Signature {
    bls_key_pair.sign(&address.abi_encode(), CS_ID_BLS_BN254)
}

pub fn sign_address_schnorr(schnorr_key_pair: &StateKeyPair, address: Address) -> StateSignature {
    let msg = [hash_bytes_to_field(&address.abi_encode()).expect("hash to field works")];
    schnorr_key_pair.sign(&msg, CS_ID_SCHNORR)
}

/// Sign an Ethereum address with an SLH-DSA key: the proof of possession `StakeTableV4` takes.
///
/// Fails with [`slh_dsa::Error::Unsupported`] in a build without the `openssl` feature of
/// `hotshot-types`.
pub fn sign_address_slh_dsa(
    slh_dsa_key: &SlhDsaPrivKey,
    address: Address,
) -> Result<SlhDsaSignature, slh_dsa::Error> {
    slh_dsa_key.sign(&address.abi_encode())
}

/// Authenticate a Schnorr signature over an Ethereum address
pub fn authenticate_schnorr_sig(
    schnorr_vk: &StateVerKey,
    address: Address,
    schnorr_sig: &StateSignature,
) -> Result<(), StakeTableSolError> {
    let msg = [hash_bytes_to_field(&address.abi_encode()).expect("hash to field works")];
    schnorr_vk.verify(&msg, schnorr_sig, CS_ID_SCHNORR)?;
    Ok(())
}

/// Authenticate a BLS signature over an Ethereum address
pub fn authenticate_bls_sig(
    bls_vk: &BLSPubKey,
    address: Address,
    bls_sig: &BLSSignature,
) -> Result<(), StakeTableSolError> {
    let msg = address.abi_encode();
    if !bls_vk.validate(&ConsensusSignature::Bls(bls_sig.clone()), &msg) {
        return Err(StakeTableSolError::InvalidBlsSignature);
    }
    Ok(())
}

/// Authenticate an SLH-DSA signature over an Ethereum address
///
/// The message is the one the BLS signature signs, under the empty SLH-DSA context.
/// `StakeTableV4` checks only the length of the signature, so this is the only check of the proof
/// of possession.
///
/// [`StakeTableSolError::SlhDsaInternal`] means that the verifier failed before it checked the
/// signature. It says nothing about the signature, so a caller must not treat it as a failed
/// proof.
///
/// OpenSSL reports a signature that does not verify as an error, so a failure inside its verify
/// call cannot be told from one and is [`StakeTableSolError::InvalidSlhDsaSignature`] too.
pub fn authenticate_slh_dsa_sig(
    slh_dsa_key: &SlhDsaKeyBytes,
    address: Address,
    slh_dsa_sig: &[u8],
) -> Result<(), StakeTableSolError> {
    let key = SlhDsaPubKey::from(*slh_dsa_key);
    let sig = SlhDsaSignature::try_from(slh_dsa_sig)?;
    key.verify(&address.abi_encode(), &sig)?;
    Ok(())
}

fn authenticate_stake_table_validator_event(
    account: Address,
    bls_vk: G2PointSol,
    schnorr_vk: EdOnBN254PointSol,
    bls_sig: G1PointSol,
    schnorr_sig: &[u8],
) -> Result<(BLSPubKey, StateVerKey), StakeTableSolError> {
    let bls_vk = BLSPubKey::try_from(bls_vk)?;
    let bls_sig_jellyfish = {
        let sigma_affine: ark_bn254::G1Affine = bls_sig.into();
        BLSSignature {
            sigma: sigma_affine.into_group(),
        }
    };
    authenticate_bls_sig(&bls_vk, account, &bls_sig_jellyfish)?;

    let schnorr_vk = authenticate_schnorr_event(account, schnorr_vk, schnorr_sig)?;
    Ok((bls_vk, schnorr_vk))
}

/// Verify the Schnorr signature of an event and return the parsed key.
fn authenticate_schnorr_event(
    account: Address,
    schnorr_vk: EdOnBN254PointSol,
    schnorr_sig: &[u8],
) -> Result<StateVerKey, StakeTableSolError> {
    let schnorr_vk = StateVerKey::try_from(schnorr_vk)?;
    let schnorr_sig_jellyfish =
        schnorr::Signature::<EdwardsConfig>::deserialize_compressed(schnorr_sig)?;
    authenticate_schnorr_sig(&schnorr_vk, account, &schnorr_sig_jellyfish)?;
    Ok(schnorr_vk)
}

/// Verify the SLH-DSA signature of an event and return the key.
fn authenticate_slh_dsa_event(
    account: Address,
    slh_dsa_vk: FixedBytes<32>,
    slh_dsa_sig: &[u8],
) -> Result<SlhDsaKeyBytes, StakeTableSolError> {
    let slh_dsa_key = SlhDsaKeyBytes(slh_dsa_vk);
    authenticate_slh_dsa_sig(&slh_dsa_key, account, slh_dsa_sig)?;
    Ok(slh_dsa_key)
}

/// Errors encountered when processing stake table events
#[derive(Debug, thiserror::Error)]
pub enum StakeTableSolError {
    #[error("Failed to deserialize Schnorr signature")]
    SchnorrSigDeserializationError(#[from] ark_serialize::SerializationError),
    #[error("BLS signature invalid")]
    InvalidBlsSignature,
    #[error("Schnorr signature invalid")]
    InvalidSchnorrSignature(#[from] jf_signature::SignatureError),
    #[error("Invalid BLS key")]
    InvalidBlsKey,
    #[error("Invalid Schnorr key")]
    InvalidSchnorrKey,
    #[error("SLH-DSA signature invalid: {0}")]
    InvalidSlhDsaSignature(#[source] slh_dsa::Error),
    /// The verifier failed before it reached a verdict. Not a statement about any signature.
    #[error("SLH-DSA verification failed to run: {0}")]
    SlhDsaInternal(#[source] slh_dsa::Error),
}

impl From<slh_dsa::Error> for StakeTableSolError {
    fn from(err: slh_dsa::Error) -> Self {
        match err {
            // What the bytes of an event decide, the same on every node, unless OpenSSL fails
            // inside its verify call: it reports that as it reports a bad signature.
            err @ (slh_dsa::Error::InvalidSignature
            | slh_dsa::Error::PublicKeyLength { .. }
            | slh_dsa::Error::SignatureLength { .. }) => Self::InvalidSlhDsaSignature(err),
            // An OpenSSL failure, or a variant added later: this node alone would drop a key.
            err => Self::SlhDsaInternal(err),
        }
    }
}

impl StakeTableV4::ValidatorRegisteredV3 {
    /// Verify the BLS and Schnorr signatures in the event and return the parsed keys.
    pub fn authenticate(&self) -> Result<(BLSPubKey, StateVerKey), StakeTableSolError> {
        authenticate_stake_table_validator_event(
            self.account,
            self.blsVK,
            self.schnorrVK,
            self.blsSig.into(),
            &self.schnorrSig,
        )
    }
}

impl StakeTableV4::ValidatorRegisteredV2 {
    /// Verify the BLS and Schnorr signatures in the event and return the parsed keys.
    pub fn authenticate(&self) -> Result<(BLSPubKey, StateVerKey), StakeTableSolError> {
        authenticate_stake_table_validator_event(
            self.account,
            self.blsVK,
            self.schnorrVK,
            self.blsSig.into(),
            &self.schnorrSig,
        )
    }
}

impl StakeTableV4::ConsensusKeysUpdatedV2 {
    /// Verify the BLS and Schnorr signatures in the event and return the parsed keys.
    pub fn authenticate(&self) -> Result<(BLSPubKey, StateVerKey), StakeTableSolError> {
        authenticate_stake_table_validator_event(
            self.account,
            self.blsVK,
            self.schnorrVK,
            self.blsSig.into(),
            &self.schnorrSig,
        )
    }
}

impl StakeTableV4::ValidatorRegisteredV4 {
    /// Verify the Schnorr signature in the event and return the parsed key.
    ///
    /// The two proofs are checked on their own: a registration with a failed SLH-DSA proof still
    /// registers the validator, without the SLH-DSA key.
    pub fn authenticate_schnorr(&self) -> Result<StateVerKey, StakeTableSolError> {
        authenticate_schnorr_event(self.account, self.schnorrVK, &self.schnorrSig)
    }

    /// Verify the SLH-DSA signature in the event and return the key.
    pub fn authenticate_slh_dsa(&self) -> Result<SlhDsaKeyBytes, StakeTableSolError> {
        authenticate_slh_dsa_event(self.account, self.slhDsaVK, &self.slhDsaSig)
    }
}

impl StakeTableV4::SlhDsaKeyUpdated {
    /// Verify the SLH-DSA signature in the event and return the key.
    pub fn authenticate(&self) -> Result<SlhDsaKeyBytes, StakeTableSolError> {
        authenticate_slh_dsa_event(self.validator, self.slhDsaVK, &self.slhDsaSig)
    }
}

impl StakeTableV4::ConsensusKeysUpdatedV4 {
    /// Verify the Schnorr and SLH-DSA signatures in the event and return the keys.
    pub fn authenticate(&self) -> Result<(StateVerKey, SlhDsaKeyBytes), StakeTableSolError> {
        let schnorr_vk =
            authenticate_schnorr_event(self.account, self.schnorrVK, &self.schnorrSig)?;
        let slh_dsa_key = authenticate_slh_dsa_event(self.account, self.slhDsaVK, &self.slhDsaSig)?;
        Ok((schnorr_vk, slh_dsa_key))
    }
}

#[cfg(test)]
mod test {
    use alloy::primitives::{Address, Bytes, FixedBytes, U256};
    use hotshot_types::{
        light_client::{StateKeyPair, StateVerKey},
        signature_key::{BLSKeyPair, BLSPrivKey, BLSPubKey},
        slh_dsa::{self, ConsensusParameterSet, ParameterSet, SlhDsaPrivKey},
    };

    use super::{
        SlhDsaKeyBytes, StakeTableSolError, StateSignatureSol, authenticate_slh_dsa_sig,
        sign_address_bls, sign_address_schnorr, sign_address_slh_dsa,
    };
    use crate::sol_types::{
        EdOnBN254PointSol, G1PointSol, G2PointSol,
        StakeTableV4::{
            ConsensusKeysUpdatedV2, ConsensusKeysUpdatedV4, SlhDsaKeyUpdated,
            ValidatorRegisteredV2, ValidatorRegisteredV4,
        },
    };

    fn check_round_trip(pk: BLSPubKey) {
        let g2 = G2PointSol::from(pk);
        let pk2 = BLSPubKey::try_from(g2).expect("valid BLS key roundtrip");
        assert_eq!(pk2, pk, "Failed to roundtrip G2PointSol to BLSPubKey: {pk}");
    }

    #[test]
    fn test_bls_g2_point_roundtrip() {
        let mut rng = rand::thread_rng();
        for _ in 0..100 {
            let pk = (&BLSPrivKey::generate(&mut rng)).into();
            check_round_trip(pk);
        }
    }

    #[test]
    fn test_bls_g2_point_alloy_migration_regression() {
        // This pubkey fails the roundtrip if "serialize_{un,}compressed" are mixed
        let s = "BLS_VER_KEY~JlRLUrn0T_MltAJXaaojwk_CnCgd0tyPny_IGdseMBLBPv9nWabIPAaS-aHmn0ARu5YZHJ7mfmGQ-alW42tkJM663Lse-Is80fyA1jnRxPsHcJDnO05oW1M1SC5LeE8sXITbuhmtG2JdTAgmLqWOxbMRmVIqS1AQXqvGGXdo5qpd";
        let pk: BLSPubKey = s.parse().unwrap();
        check_round_trip(pk);
    }

    #[test]
    fn test_validator_registered_event_authentication() {
        for _ in 0..10 {
            let bls_key_pair = BLSKeyPair::generate(&mut rand::thread_rng());
            let schnorr_key_pair = StateKeyPair::generate();
            let address = Address::random();

            let bls_sig = sign_address_bls(&bls_key_pair, address);
            let schnorr_sig = sign_address_schnorr(&schnorr_key_pair, address);

            let valid_event = ValidatorRegisteredV2 {
                account: address,
                blsVK: bls_key_pair.ver_key().into(),
                schnorrVK: schnorr_key_pair.ver_key().into(),
                commission: 1000, // 10%
                blsSig: G1PointSol::from(bls_sig.clone()).into(),
                schnorrSig: StateSignatureSol::from(schnorr_sig.clone()).into(),
                metadataUri: "dummy-meta".to_string(),
            };
            assert!(valid_event.authenticate().is_ok());

            let wrong_bls_sig =
                sign_address_bls(&BLSKeyPair::generate(&mut rand::thread_rng()), address);
            let mut bad_bls_event = valid_event.clone();
            bad_bls_event.blsSig = G1PointSol::from(wrong_bls_sig).into();
            assert!(bad_bls_event.authenticate().is_err());

            let wrong_schnorr_sig = sign_address_schnorr(&StateKeyPair::generate(), address);
            let mut bad_schnorr_event = valid_event.clone();
            bad_schnorr_event.schnorrSig = StateSignatureSol::from(wrong_schnorr_sig).into();
            assert!(bad_schnorr_event.authenticate().is_err());
        }
    }

    #[test]
    fn test_zero_g2_bls_pubkey_conversion_is_err() {
        let zero_g2 = G2PointSol {
            x0: U256::ZERO,
            x1: U256::ZERO,
            y0: U256::ZERO,
            y1: U256::ZERO,
        };
        assert!(BLSPubKey::try_from(zero_g2).is_err());
    }

    #[test]
    fn test_zero_g2_authenticate_returns_err_not_panic() {
        use alloy::primitives::Bytes;
        let event = ConsensusKeysUpdatedV2 {
            account: Address::random(),
            blsVK: G2PointSol {
                x0: U256::ZERO,
                x1: U256::ZERO,
                y0: U256::ZERO,
                y1: U256::ZERO,
            },
            schnorrVK: StateKeyPair::generate().ver_key().into(),
            blsSig: G1PointSol {
                x: U256::ZERO,
                y: U256::ZERO,
            }
            .into(),
            schnorrSig: Bytes::from(vec![0u8; 64]),
        };
        assert!(event.authenticate().is_err());
    }

    #[test]
    fn test_consensus_keys_updated_event_authentication() {
        for _ in 0..10 {
            let bls_key_pair = BLSKeyPair::generate(&mut rand::thread_rng());
            let schnorr_key_pair = StateKeyPair::generate();
            let address = Address::random();

            let bls_sig = sign_address_bls(&bls_key_pair, address);
            let schnorr_sig = sign_address_schnorr(&schnorr_key_pair, address);

            let valid_event = ConsensusKeysUpdatedV2 {
                account: address,
                blsVK: bls_key_pair.ver_key().into(),
                schnorrVK: schnorr_key_pair.ver_key().into(),
                blsSig: G1PointSol::from(bls_sig.clone()).into(),
                schnorrSig: StateSignatureSol::from(schnorr_sig.clone()).into(),
            };
            let (bls, schnorr) = valid_event.authenticate().expect("valid keys parse");
            assert_eq!(bls, bls_key_pair.ver_key());
            assert_eq!(schnorr, schnorr_key_pair.ver_key());

            let wrong_bls_sig =
                sign_address_bls(&BLSKeyPair::generate(&mut rand::thread_rng()), address);
            let mut bad_bls_event = valid_event.clone();
            bad_bls_event.blsSig = G1PointSol::from(wrong_bls_sig).into();
            assert!(bad_bls_event.authenticate().is_err());

            let wrong_schnorr_sig = sign_address_schnorr(&StateKeyPair::generate(), address);
            let mut bad_schnorr_event = valid_event.clone();
            bad_schnorr_event.schnorrSig = StateSignatureSol::from(wrong_schnorr_sig).into();
            assert!(bad_schnorr_event.authenticate().is_err());
        }
    }

    #[test]
    fn test_zero_schnorr_verkey_conversion_is_err() {
        let zero_ed = EdOnBN254PointSol {
            x: U256::ZERO,
            y: U256::ZERO,
        };
        assert!(StateVerKey::try_from(zero_ed).is_err());
    }

    #[test]
    fn test_zero_schnorr_authenticate_returns_err_not_panic() {
        use alloy::primitives::Bytes;
        let bls_key_pair = BLSKeyPair::generate(&mut rand::thread_rng());
        let address = Address::random();
        let bls_sig = sign_address_bls(&bls_key_pair, address);
        let event = ValidatorRegisteredV2 {
            account: address,
            blsVK: bls_key_pair.ver_key().into(),
            schnorrVK: EdOnBN254PointSol {
                x: U256::ZERO,
                y: U256::ZERO,
            },
            commission: 0,
            blsSig: G1PointSol::from(bls_sig).into(),
            schnorrSig: Bytes::from(vec![0u8; 64]),
            metadataUri: String::new(),
        };
        assert!(event.authenticate().is_err());
    }

    /// Coordinates outside the base field must be rejected; `u256_to_field`
    /// would otherwise silently reduce them mod p.
    #[test]
    fn test_schnorr_verkey_out_of_range_is_err() {
        let out_of_range = EdOnBN254PointSol {
            x: U256::MAX,
            y: U256::from(1),
        };
        assert!(StateVerKey::try_from(out_of_range).is_err());
    }

    /// The twisted Edwards identity (0, 1) is on-curve and in the prime-order
    /// subgroup but is not a valid verification key and must be rejected.
    #[test]
    fn test_schnorr_identity_point_is_err() {
        let identity = EdOnBN254PointSol {
            x: U256::ZERO,
            y: U256::from(1),
        };
        let point: ark_ed_on_bn254::EdwardsAffine = identity.into();
        assert!(point.is_on_curve());
        assert!(point.is_in_correct_subgroup_assuming_on_curve());
        assert!(StateVerKey::try_from(identity).is_err());
    }

    /// A validly generated Schnorr key must round-trip through the conversion.
    #[test]
    fn test_valid_schnorr_verkey_roundtrips() {
        let vk = StateKeyPair::generate().ver_key();
        let sol: EdOnBN254PointSol = vk.clone().into();
        assert_eq!(StateVerKey::try_from(sol).expect("valid key"), vk);
    }

    /// The contract checks a proof only by this length, so a consensus parameter set with another
    /// signature length could not register a key.
    /// The proof signs what the BLS proof signs: the address as `abi.encode` pads it to a word.
    #[test]
    fn test_slh_dsa_proof_signs_the_abi_encoded_address() {
        let key = SlhDsaPrivKey::generate().unwrap();
        let address = Address::random();
        let word = [&[0u8; 12][..], address.as_slice()].concat();

        let proof = key.sign(&word).unwrap();
        authenticate_slh_dsa_sig(&key_bytes(&key), address, proof.as_bytes()).unwrap();
        let signed = sign_address_slh_dsa(&key, address).unwrap();
        key.public_key().verify(&word, &signed).unwrap();

        let unpadded = key.sign(address.as_slice()).unwrap();
        assert_invalid_slh_dsa_sig(authenticate_slh_dsa_sig(
            &key_bytes(&key),
            address,
            unpadded.as_bytes(),
        ));
    }

    #[test]
    fn test_authenticate_slh_dsa_sig() {
        let key = SlhDsaPrivKey::generate().unwrap();
        let address = Address::random();
        let proof = slh_dsa_proof(&key, address);

        authenticate_slh_dsa_sig(&key_bytes(&key), address, &proof).unwrap();

        // A proof made for another address.
        assert_invalid_slh_dsa_sig(authenticate_slh_dsa_sig(
            &key_bytes(&key),
            Address::random(),
            &proof,
        ));

        // A proof under another key.
        let other_key = SlhDsaPrivKey::generate().unwrap();
        assert_invalid_slh_dsa_sig(authenticate_slh_dsa_sig(
            &key_bytes(&other_key),
            address,
            &proof,
        ));

        // A proof with one bit flipped.
        let mut tampered = proof.to_vec();
        tampered[0] ^= 0x01;
        assert_invalid_slh_dsa_sig(authenticate_slh_dsa_sig(
            &key_bytes(&key),
            address,
            &tampered,
        ));
    }

    /// The contract rejects these lengths, so they reach a node only through a bug. They must
    /// still be an error and not a panic.
    #[test]
    fn test_authenticate_slh_dsa_sig_wrong_length_is_err() {
        let key = SlhDsaPrivKey::generate().unwrap();
        let address = Address::random();
        let proof = slh_dsa_proof(&key, address);

        let mut too_long = proof.to_vec();
        too_long.push(0);
        for wrong_length in [&[][..], &proof[..proof.len() - 1], &too_long[..]] {
            let result = authenticate_slh_dsa_sig(&key_bytes(&key), address, wrong_length);
            assert!(
                matches!(
                    result,
                    Err(StakeTableSolError::InvalidSlhDsaSignature(
                        slh_dsa::Error::SignatureLength { .. }
                    ))
                ),
                "length {}: {result:?}",
                wrong_length.len()
            );
        }
    }

    /// The contract accepts the all-zero key. It is one more key whose proof fails.
    #[test]
    fn test_authenticate_slh_dsa_sig_zero_key_is_err() {
        let key = SlhDsaPrivKey::generate().unwrap();
        let address = Address::random();
        let zero_key = SlhDsaKeyBytes::from([0u8; 32]);

        let proof = slh_dsa_proof(&key, address);
        assert_invalid_slh_dsa_sig(authenticate_slh_dsa_sig(&zero_key, address, &proof));

        let zero_proof = vec![0u8; ConsensusParameterSet::SIGNATURE_LEN];
        assert_invalid_slh_dsa_sig(authenticate_slh_dsa_sig(&zero_key, address, &zero_proof));
    }

    /// Only an error that the bytes of an event decide is a failed proof. Any other, such as an
    /// OpenSSL failure, would drop a key on this node only.
    #[test]
    fn test_slh_dsa_internal_error_is_not_an_invalid_signature() {
        // Stands for an error no verification of an event returns; the test cannot build an
        // OpenSSL one.
        assert!(matches!(
            StakeTableSolError::from(slh_dsa::Error::PublicKeyMismatch),
            StakeTableSolError::SlhDsaInternal(slh_dsa::Error::PublicKeyMismatch)
        ));
        let length = slh_dsa::Error::PublicKeyLength {
            expected: 32,
            actual: 0,
        };
        assert_invalid_slh_dsa_sig(Err::<(), _>(length.into()));
        assert_invalid_slh_dsa_sig(Err::<(), _>(slh_dsa::Error::InvalidSignature.into()));
    }

    #[test]
    fn test_validator_registered_v4_event_authentication() {
        let schnorr_key_pair = StateKeyPair::generate();
        let slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
        let address = Address::random();

        let valid_event = ValidatorRegisteredV4 {
            account: address,
            schnorrVK: EdOnBN254PointSol::from(schnorr_key_pair.ver_key()),
            commission: 1000, // 10%
            schnorrSig: StateSignatureSol::from(sign_address_schnorr(&schnorr_key_pair, address))
                .into(),
            metadataUri: "dummy-meta".to_string(),
            x25519Key: FixedBytes([1u8; 32]),
            p2pAddr: "127.0.0.1:8080".to_string(),
            slhDsaVK: FixedBytes(key_bytes(&slh_dsa_key).into()),
            slhDsaSig: slh_dsa_proof(&slh_dsa_key, address),
        };
        let schnorr = valid_event.authenticate_schnorr().expect("valid proof");
        let slh_dsa = valid_event.authenticate_slh_dsa().expect("valid proof");
        assert_eq!(schnorr, schnorr_key_pair.ver_key());
        assert_eq!(slh_dsa, key_bytes(&slh_dsa_key));

        // A bad Schnorr proof does not hide a good SLH-DSA proof.
        let mut bad_schnorr_event = valid_event.clone();
        bad_schnorr_event.schnorrSig =
            StateSignatureSol::from(sign_address_schnorr(&StateKeyPair::generate(), address))
                .into();
        assert!(matches!(
            bad_schnorr_event.authenticate_schnorr(),
            Err(StakeTableSolError::InvalidSchnorrSignature(_))
        ));
        assert_eq!(bad_schnorr_event.authenticate_slh_dsa().unwrap(), slh_dsa);

        // A bad SLH-DSA proof does not hide a good Schnorr proof.
        let mut bad_slh_dsa_event = valid_event.clone();
        bad_slh_dsa_event.slhDsaSig = slh_dsa_proof(&SlhDsaPrivKey::generate().unwrap(), address);
        assert_eq!(bad_slh_dsa_event.authenticate_schnorr().unwrap(), schnorr);
        assert_invalid_slh_dsa_sig(bad_slh_dsa_event.authenticate_slh_dsa());

        // Both proofs are bound to the account.
        let mut other_account_event = valid_event.clone();
        other_account_event.account = Address::random();
        assert!(other_account_event.authenticate_schnorr().is_err());
        assert_invalid_slh_dsa_sig(other_account_event.authenticate_slh_dsa());
    }

    #[test]
    fn test_slh_dsa_key_updated_event_authentication() {
        let slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
        let address = Address::random();

        let valid_event = SlhDsaKeyUpdated {
            validator: address,
            slhDsaVK: FixedBytes(key_bytes(&slh_dsa_key).into()),
            slhDsaSig: slh_dsa_proof(&slh_dsa_key, address),
        };
        assert_eq!(
            valid_event.authenticate().expect("valid proof"),
            key_bytes(&slh_dsa_key)
        );

        let mut other_validator_event = valid_event.clone();
        other_validator_event.validator = Address::random();
        assert_invalid_slh_dsa_sig(other_validator_event.authenticate());

        let mut other_key_event = valid_event.clone();
        other_key_event.slhDsaVK =
            FixedBytes(key_bytes(&SlhDsaPrivKey::generate().unwrap()).into());
        assert_invalid_slh_dsa_sig(other_key_event.authenticate());

        let mut zero_key_event = valid_event.clone();
        zero_key_event.slhDsaVK = FixedBytes::ZERO;
        assert_invalid_slh_dsa_sig(zero_key_event.authenticate());

        let mut short_sig_event = valid_event.clone();
        short_sig_event.slhDsaSig = Bytes::copy_from_slice(&valid_event.slhDsaSig[1..]);
        assert_invalid_slh_dsa_sig(short_sig_event.authenticate());
    }

    #[test]
    fn test_consensus_keys_updated_v4_event_authentication() {
        let schnorr_key_pair = StateKeyPair::generate();
        let slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
        let address = Address::random();

        let valid_event = ConsensusKeysUpdatedV4 {
            account: address,
            schnorrVK: EdOnBN254PointSol::from(schnorr_key_pair.ver_key()),
            schnorrSig: StateSignatureSol::from(sign_address_schnorr(&schnorr_key_pair, address))
                .into(),
            slhDsaVK: FixedBytes(key_bytes(&slh_dsa_key).into()),
            slhDsaSig: slh_dsa_proof(&slh_dsa_key, address),
        };
        let (schnorr, slh_dsa) = valid_event.authenticate().expect("valid proofs");
        assert_eq!(schnorr, schnorr_key_pair.ver_key());
        assert_eq!(slh_dsa, key_bytes(&slh_dsa_key));

        // One good proof does not carry a bad one, in either direction.
        let mut bad_schnorr_event = valid_event.clone();
        bad_schnorr_event.schnorrSig =
            StateSignatureSol::from(sign_address_schnorr(&StateKeyPair::generate(), address))
                .into();
        assert!(matches!(
            bad_schnorr_event.authenticate(),
            Err(StakeTableSolError::InvalidSchnorrSignature(_))
        ));

        let mut bad_slh_dsa_event = valid_event.clone();
        bad_slh_dsa_event.slhDsaSig = slh_dsa_proof(&SlhDsaPrivKey::generate().unwrap(), address);
        assert_invalid_slh_dsa_sig(bad_slh_dsa_event.authenticate());

        let mut zero_slh_dsa_key_event = valid_event.clone();
        zero_slh_dsa_key_event.slhDsaVK = FixedBytes::ZERO;
        assert_invalid_slh_dsa_sig(zero_slh_dsa_key_event.authenticate());

        let mut zero_schnorr_key_event = valid_event.clone();
        zero_schnorr_key_event.schnorrVK = EdOnBN254PointSol {
            x: U256::ZERO,
            y: U256::ZERO,
        };
        assert!(matches!(
            zero_schnorr_key_event.authenticate(),
            Err(StakeTableSolError::InvalidSchnorrKey)
        ));

        let mut other_account_event = valid_event.clone();
        other_account_event.account = Address::random();
        assert!(other_account_event.authenticate().is_err());
    }

    fn key_bytes(key: &SlhDsaPrivKey) -> SlhDsaKeyBytes {
        let bytes: [u8; 32] = key.public_key().as_bytes().try_into().unwrap();
        bytes.into()
    }

    fn slh_dsa_proof(key: &SlhDsaPrivKey, address: Address) -> Bytes {
        let signature = sign_address_slh_dsa(key, address).unwrap();
        signature.as_bytes().to_vec().into()
    }

    #[track_caller]
    fn assert_invalid_slh_dsa_sig<T: std::fmt::Debug>(result: Result<T, StakeTableSolError>) {
        assert!(
            matches!(result, Err(StakeTableSolError::InvalidSlhDsaSignature(_))),
            "{result:?}"
        );
    }

    /// The StakeTableV4 copies of the V2 and V3 events with BLS and Schnorr proofs.
    mod v4_copies_with_bls_proofs {
        use alloy::primitives::{Address, Bytes, FixedBytes, U256};
        use hotshot_types::{
            light_client::{StateKeyPair, StateVerKey},
            signature_key::{BLSKeyPair, BLSPubKey},
        };

        use super::super::{
            StakeTableSolError, StateSignatureSol, sign_address_bls, sign_address_schnorr,
        };
        use crate::sol_types::{
            EdOnBN254PointSol, G1PointSol, G2PointSol, StakeTableV4, stake_table_v4,
        };

        /// `StakeTableV4::ValidatorRegisteredV2::authenticate` returns the keys of valid proofs
        /// and rejects a bad BLS proof, a bad Schnorr proof and the zero BLS key.
        #[test]
        fn test_v4_validator_registered_v2_authenticates_its_proofs() {
            let signer = Signer::random();
            let valid = StakeTableV4::ValidatorRegisteredV2 {
                account: signer.account,
                blsVK: signer.bls_vk(),
                schnorrVK: signer.schnorr_vk(),
                commission: 1000,
                blsSig: signer.bls_sig(),
                schnorrSig: signer.schnorr_sig(),
                metadataUri: "dummy-meta".to_string(),
            };
            assert_checks_proofs(
                &signer,
                StakeTableV4::ValidatorRegisteredV2::authenticate,
                StakeTableV4::ValidatorRegisteredV2 {
                    blsSig: signer.bls_sig_of_another_key(),
                    ..valid.clone()
                },
                StakeTableV4::ValidatorRegisteredV2 {
                    schnorrSig: signer.schnorr_sig_of_another_key(),
                    ..valid.clone()
                },
                StakeTableV4::ValidatorRegisteredV2 {
                    blsVK: zero_g2(),
                    ..valid.clone()
                },
                valid,
            );
        }

        /// `StakeTableV4::ValidatorRegisteredV3::authenticate` returns the keys of valid proofs
        /// and rejects a bad BLS proof, a bad Schnorr proof and the zero BLS key.
        #[test]
        fn test_v4_validator_registered_v3_authenticates_its_proofs() {
            let signer = Signer::random();
            let valid = StakeTableV4::ValidatorRegisteredV3 {
                account: signer.account,
                blsVK: signer.bls_vk(),
                schnorrVK: signer.schnorr_vk(),
                commission: 1000,
                blsSig: signer.bls_sig(),
                schnorrSig: signer.schnorr_sig(),
                metadataUri: "dummy-meta".to_string(),
                x25519Key: FixedBytes([1u8; 32]),
                p2pAddr: "127.0.0.1:8080".to_string(),
            };
            assert_checks_proofs(
                &signer,
                StakeTableV4::ValidatorRegisteredV3::authenticate,
                StakeTableV4::ValidatorRegisteredV3 {
                    blsSig: signer.bls_sig_of_another_key(),
                    ..valid.clone()
                },
                StakeTableV4::ValidatorRegisteredV3 {
                    schnorrSig: signer.schnorr_sig_of_another_key(),
                    ..valid.clone()
                },
                StakeTableV4::ValidatorRegisteredV3 {
                    blsVK: zero_g2(),
                    ..valid.clone()
                },
                valid,
            );
        }

        /// `StakeTableV4::ConsensusKeysUpdatedV2::authenticate` returns the keys of valid proofs
        /// and rejects a bad BLS proof, a bad Schnorr proof and the zero BLS key.
        #[test]
        fn test_v4_consensus_keys_updated_v2_authenticates_its_proofs() {
            let signer = Signer::random();
            let valid = StakeTableV4::ConsensusKeysUpdatedV2 {
                account: signer.account,
                blsVK: signer.bls_vk(),
                schnorrVK: signer.schnorr_vk(),
                blsSig: signer.bls_sig(),
                schnorrSig: signer.schnorr_sig(),
            };
            assert_checks_proofs(
                &signer,
                StakeTableV4::ConsensusKeysUpdatedV2::authenticate,
                StakeTableV4::ConsensusKeysUpdatedV2 {
                    blsSig: signer.bls_sig_of_another_key(),
                    ..valid.clone()
                },
                StakeTableV4::ConsensusKeysUpdatedV2 {
                    schnorrSig: signer.schnorr_sig_of_another_key(),
                    ..valid.clone()
                },
                StakeTableV4::ConsensusKeysUpdatedV2 {
                    blsVK: zero_g2(),
                    ..valid.clone()
                },
                valid,
            );
        }

        /// An account with its key pairs, and the proofs over the account that the contract
        /// takes.
        struct Signer {
            account: Address,
            bls: BLSKeyPair,
            schnorr: StateKeyPair,
        }

        impl Signer {
            fn random() -> Self {
                Self {
                    account: Address::random(),
                    bls: BLSKeyPair::generate(&mut rand::thread_rng()),
                    schnorr: StateKeyPair::generate(),
                }
            }

            fn keys(&self) -> (BLSPubKey, StateVerKey) {
                (self.bls.ver_key(), self.schnorr.ver_key())
            }

            fn bls_vk(&self) -> G2PointSol {
                G2PointSol::from(self.bls.ver_key())
            }

            fn schnorr_vk(&self) -> EdOnBN254PointSol {
                EdOnBN254PointSol::from(self.schnorr.ver_key())
            }

            fn bls_sig(&self) -> stake_table_v4::BN254::G1Point {
                G1PointSol::from(sign_address_bls(&self.bls, self.account)).into()
            }

            fn schnorr_sig(&self) -> Bytes {
                StateSignatureSol::from(sign_address_schnorr(&self.schnorr, self.account)).into()
            }

            /// A BLS proof over the account, by another key.
            fn bls_sig_of_another_key(&self) -> stake_table_v4::BN254::G1Point {
                let other = BLSKeyPair::generate(&mut rand::thread_rng());
                G1PointSol::from(sign_address_bls(&other, self.account)).into()
            }

            /// A Schnorr proof over the account, by another key.
            fn schnorr_sig_of_another_key(&self) -> Bytes {
                let other = StateKeyPair::generate();
                StateSignatureSol::from(sign_address_schnorr(&other, self.account)).into()
            }
        }

        fn zero_g2() -> G2PointSol {
            G2PointSol {
                x0: U256::ZERO,
                x1: U256::ZERO,
                y0: U256::ZERO,
                y1: U256::ZERO,
            }
        }

        #[track_caller]
        fn assert_checks_proofs<E>(
            signer: &Signer,
            authenticate: impl Fn(&E) -> Result<(BLSPubKey, StateVerKey), StakeTableSolError>,
            bad_bls_sig: E,
            bad_schnorr_sig: E,
            zero_bls_key: E,
            valid: E,
        ) {
            assert_eq!(authenticate(&valid).expect("valid proofs"), signer.keys());

            let result = authenticate(&bad_bls_sig);
            assert!(
                matches!(result, Err(StakeTableSolError::InvalidBlsSignature)),
                "{result:?}"
            );

            let result = authenticate(&bad_schnorr_sig);
            assert!(
                matches!(result, Err(StakeTableSolError::InvalidSchnorrSignature(_))),
                "{result:?}"
            );

            let result = authenticate(&zero_bls_key);
            assert!(result.is_err(), "{result:?}");
        }
    }
}

// Solidity `validateP2pAddr` and Rust `NetAddr::from_str` both parse `host:port` strings.
// If Solidity accepts an address that Rust rejects, the validator's p2p address is silently
// dropped and they become unreachable for cliquenet. This proptest deploys StakeTableV3
// on anvil and fuzzes the property: Solidity accepts => Rust accepts.
#[cfg(test)]
mod proptest_p2p_addr {
    use alloy::providers::ProviderBuilder;
    use hotshot_types::addr::NetAddr;
    use proptest::{
        prelude::*,
        test_runner::{Config as ProptestConfig, TestRunner},
    };

    use crate::sol_types::StakeTableV3;

    fn p2p_addr_strategy() -> impl Strategy<Value = String> {
        prop_oneof![
            // Valid IPv4:port
            (1..255u8, 1..255u8, 1..255u8, 1..255u8, 1..65535u16)
                .prop_map(|(a, b, c, d, p)| format!("{a}.{b}.{c}.{d}:{p}")),
            // Valid hostname:port
            ("[a-z][a-z0-9.-]{0,20}", 1..65535u16).prop_map(|(h, p)| format!("{h}:{p}")),
            // Edge: missing port
            "[a-z][a-z0-9.-]{0,20}".prop_map(|h| h.to_string()),
            // Edge: empty string
            Just("".to_string()),
            // Edge: port 0
            "[a-z]{1,10}".prop_map(|h| format!("{h}:0")),
            // Edge: leading zero port
            "[a-z]{1,10}".prop_map(|h| format!("{h}:08080")),
            // Edge: port too large
            "[a-z]{1,10}".prop_map(|h| format!("{h}:99999")),
            // Edge: non-digit port
            ("[a-z]{1,10}", "[a-z]{1,5}").prop_map(|(h, p)| format!("{h}:{p}")),
            // Edge: just a colon
            Just(":".to_string()),
            // Edge: colon at start
            (1..65535u16).prop_map(|p| format!(":{p}")),
            // Multiple colons (IPv6-like)
            (1..65535u16).prop_map(|p| format!("::1:{p}")),
            // Bracketed IPv6
            (1..65535u16).prop_map(|p| format!("[::1]:{p}")),
            // Two valid addresses concatenated
            (1..255u8, 1..255u8, 1..65535u16, 1..65535u16)
                .prop_map(|(a, b, p1, p2)| format!("{a}.{b}.0.1:{p1},{a}.{b}.0.2:{p2}")),
            // Host with special chars
            ("[a-z]{1,5}", 1..65535u16).prop_map(|(h, p)| format!("{h}_name:{p}")),
            // Whitespace in host or port
            ("[a-z]{1,5}", 1..65535u16).prop_map(|(h, p)| format!(" {h}:{p} ")),
            // Double colon before port
            "[a-z]{1,5}".prop_map(|h| format!("{h}::8080")),
            // Long host (around Solidity 512 byte boundary)
            (400..600usize, 1..65535u16).prop_map(|(len, p)| format!("{}:{p}", "a".repeat(len))),
            // Random bytes (UTF-8 lossy, up to Solidity max of 512)
            prop::collection::vec(any::<u8>(), 0..512)
                .prop_map(|v| String::from_utf8_lossy(&v).to_string()),
        ]
    }

    #[test]
    fn solidity_rust_p2p_validation_equivalence() {
        let rt = tokio::runtime::Runtime::new().unwrap();

        let provider = ProviderBuilder::new().connect_anvil_with_wallet();
        let contract_addr = rt.block_on(async {
            let contract = StakeTableV3::deploy(&provider).await.unwrap();
            *contract.address()
        });
        let contract = StakeTableV3::new(contract_addr, &provider);

        let cases = std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(512);
        let mut runner = TestRunner::new(ProptestConfig {
            cases,
            ..ProptestConfig::default()
        });

        runner
            .run(&p2p_addr_strategy(), |addr_str| {
                let (sol_valid, rust_valid) = rt.block_on(async {
                    let sol_valid = contract
                        .validateP2pAddr(addr_str.clone())
                        .call()
                        .await
                        .is_ok();
                    let rust_valid = addr_str.parse::<NetAddr>().is_ok();
                    (sol_valid, rust_valid)
                });

                if sol_valid {
                    prop_assert!(
                        rust_valid,
                        "Solidity accepted '{}' but Rust rejected it",
                        addr_str
                    );
                }
                Ok(())
            })
            .unwrap();
    }
}
