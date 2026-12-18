use std::{collections::HashMap, sync::Arc};

use alloy::{
    primitives::{Address, Log, U256},
    transports::{RpcError, TransportErrorKind},
};
#[cfg(feature = "node")]
use async_lock::OnceCell;
use async_lock::{Mutex, RwLock};
use committable::{Commitment, Committable, RawCommitmentBuilder};
use derive_more::derive::{From, Into};
use hotshot_contract_adapter::{
    sol_types::{
        StakeTableV3::{
            CommissionUpdated, ConsensusKeysUpdated, ConsensusKeysUpdatedV2, Delegated,
            P2pAddrUpdated, Undelegated, UndelegatedV2, ValidatorExit, ValidatorExitV2,
            ValidatorRegistered, ValidatorRegisteredV2, ValidatorRegisteredV3, X25519KeyUpdated,
        },
        StakeTableV4::{ConsensusKeysUpdatedV4, SlhDsaKeyUpdated, ValidatorRegisteredV4},
    },
    stake_table::{Ed448KeyBytes, SlhDsaKeyBytes},
};
use hotshot_types::{
    PeerConfig,
    addr::{InvalidNetAddr, NetAddr},
    data::EpochNumber,
    hybrid::HybridPubKey,
    light_client::StateVerKey,
    network::PeerConfigKeys,
    signature_key::BLSPubKey,
    traits::signature_key::{SchemeId, SignatureKey},
    x25519,
};
use itertools::Itertools;
use jf_utils::to_bytes;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::task::JoinHandle;
use vbs::version::Version;
use versions::{NEW_PROTOCOL_VERSION, SLH_DSA_VERSION};

#[cfg(feature = "node")]
use super::L1Client;
use crate::{
    AuthenticatedValidatorMap, PubKey, SeqTypes,
    traits::{MembershipPersistence, StateCatchup},
    v0::{ChainConfig, impls::StakeTableHash},
    v0_3::RewardAmount,
};
/// Stake table holding all staking information (DA and non-DA stakers)
#[derive(Debug, Clone, Serialize, Deserialize, From)]
pub struct CombinedStakeTable(Vec<PeerConfigKeys<SeqTypes>>);

#[derive(Clone, Debug, From, Into, Serialize, Deserialize, PartialEq, Eq)]
/// NewType to disambiguate DA Membership
pub struct DAMembers(pub Vec<PeerConfig<SeqTypes>>);

#[derive(Clone, Debug, From, Into, Serialize, Deserialize, PartialEq, Eq)]
/// NewType to disambiguate StakeTable
pub struct StakeTable(pub Vec<PeerConfig<SeqTypes>>);

pub(crate) fn to_fixed_bytes(value: U256) -> [u8; std::mem::size_of::<U256>()] {
    let bytes: [u8; std::mem::size_of::<U256>()] = value.to_le_bytes();
    bytes
}

/// Validator as registered in the stake table contract.
///
/// `stake_table_key` is `None` when the on-chain BLS key is unparsable
/// (e.g. the Solidity all-zero G2 point); such validators are always
/// unauthenticated and excluded from the active set. It is also `None`
/// for a validator registered through StakeTableV4, which has no BLS key
/// and may be authenticated.
/// `state_ver_key` is `None` when the on-chain Schnorr key is unparsable
/// (e.g. the all-zero EdOnBN254 point); such validators are likewise always
/// unauthenticated and excluded from the active set.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(bound(deserialize = ""))]
pub struct RegisteredValidator<KEY: SignatureKey> {
    pub account: Address,
    /// The peer's public key
    pub stake_table_key: Option<KEY>,
    /// the peer's state public key
    pub state_ver_key: Option<StateVerKey>,
    /// the peer's stake
    pub stake: U256,
    // commission
    // TODO: MA commission is only valid from 0 to 10_000. Add newtype to enforce this.
    pub commission: u16,
    pub delegators: HashMap<Address, U256>,
    /// Whether the validator's registration signature has been verified.
    /// Contract can verify BLS but only length-check Schnorr. A StakeTableV4
    /// registration has no BLS key, so for it this is the Schnorr proof alone.
    pub authenticated: bool,
    /// Public X25519 key for network communication.
    pub x25519_key: Option<x25519::PublicKey>,
    /// Network address.
    pub p2p_addr: Option<NetAddr>,
    /// SLH-DSA key, which signs consensus messages from `SLH_DSA_VERSION` on.
    pub slh_dsa_key: Option<SlhDsaKeyBytes>,
    /// Ed448 key, which signs consensus messages beside the SLH-DSA key from `SLH_DSA_VERSION`
    /// on. No L1 event sets it yet.
    pub ed448_key: Option<Ed448KeyBytes>,
}

#[cfg(feature = "rlp")]
mod registered_validator_rlp {
    use alloy::primitives::FixedBytes;
    use alloy_rlp::{Decodable, Encodable, RlpDecodable, RlpEncodable};
    use anyhow::Context;

    use super::*;

    #[derive(RlpEncodable, RlpDecodable, PartialEq, Eq, PartialOrd, Ord)]
    struct DelegatorRlp {
        address: Address,
        stake: U256,
    }

    #[derive(RlpEncodable, RlpDecodable)]
    #[rlp(trailing(canonical))]
    struct RegisteredValidatorRlp {
        account: Address,
        stake: U256,
        commission: u16,
        delegators: Vec<DelegatorRlp>,
        authenticated: bool,
        stake_table_key: Option<Vec<u8>>,
        state_ver_key: Option<Vec<u8>>,
        x25519_key: Option<Vec<u8>>,
        p2p_addr: Option<Vec<u8>>,
        // An RLP string of the 32 bytes L1 stores; decoding rejects any other length.
        slh_dsa_key: Option<FixedBytes<32>>,
        // An RLP string of the key's 57 bytes; decoding rejects any other length.
        ed448_key: Option<FixedBytes<57>>,
    }

    impl<KEY: SignatureKey> TryFrom<&RegisteredValidator<KEY>> for RegisteredValidatorRlp {
        type Error = anyhow::Error;

        fn try_from(v: &RegisteredValidator<KEY>) -> Result<Self, Self::Error> {
            let mut delegators = v
                .delegators
                .iter()
                .map(|(&address, &stake)| DelegatorRlp { address, stake })
                .collect::<Vec<_>>();
            // The order of delegators thus far depends on hashing. Sort to make the order
            // canonical.
            delegators.sort();

            Ok(Self {
                account: v.account,
                stake: v.stake,
                commission: v.commission,
                delegators,
                authenticated: v.authenticated,
                stake_table_key: match &v.stake_table_key {
                    Some(key) => {
                        Some(bincode::serialize(key).context("serializing stake_table_key")?)
                    },
                    None => None,
                },
                state_ver_key: match &v.state_ver_key {
                    Some(key) => {
                        Some(bincode::serialize(key).context("serializing state_ver_key")?)
                    },
                    None => None,
                },
                x25519_key: match &v.x25519_key {
                    Some(key) => Some(bincode::serialize(key).context("serializing x25519_key")?),
                    None => None,
                },
                p2p_addr: match &v.p2p_addr {
                    Some(addr) => Some(bincode::serialize(addr).context("serializing p2p2_addr")?),
                    None => None,
                },
                slh_dsa_key: v.slh_dsa_key.map(|key| FixedBytes(<[u8; 32]>::from(key))),
                ed448_key: v.ed448_key.map(|key| FixedBytes(<[u8; 57]>::from(key))),
            })
        }
    }

    impl<KEY: SignatureKey> TryFrom<RegisteredValidatorRlp> for RegisteredValidator<KEY> {
        type Error = anyhow::Error;

        fn try_from(v: RegisteredValidatorRlp) -> Result<Self, Self::Error> {
            Ok(Self {
                account: v.account,
                stake: v.stake,
                commission: v.commission,
                delegators: v
                    .delegators
                    .into_iter()
                    .map(|d| (d.address, d.stake))
                    .collect(),
                authenticated: v.authenticated,
                stake_table_key: if let Some(bytes) = &v.stake_table_key {
                    Some(bincode::deserialize(bytes).context("deserializing stake_table_key")?)
                } else {
                    None
                },
                state_ver_key: if let Some(bytes) = &v.state_ver_key {
                    Some(bincode::deserialize(bytes).context("deserializing state_ver_key")?)
                } else {
                    None
                },
                x25519_key: if let Some(bytes) = &v.x25519_key {
                    Some(bincode::deserialize(bytes).context("deserializing x25519_key")?)
                } else {
                    None
                },
                p2p_addr: if let Some(bytes) = &v.p2p_addr {
                    Some(bincode::deserialize(bytes).context("deserializing p2p_addr")?)
                } else {
                    None
                },
                slh_dsa_key: v.slh_dsa_key.map(|bytes| SlhDsaKeyBytes::from(bytes.0)),
                ed448_key: v.ed448_key.map(|bytes| Ed448KeyBytes::from(bytes.0)),
            })
        }
    }

    impl<KEY: SignatureKey> Encodable for RegisteredValidator<KEY> {
        fn encode(&self, out: &mut dyn alloy_rlp::BufMut) {
            RegisteredValidatorRlp::try_from(self)
                .expect("failed to canonicalize RegisteredValidator")
                .encode(out);
        }

        fn length(&self) -> usize {
            RegisteredValidatorRlp::try_from(self)
                .expect("failed to canonicalize RegisteredValidator")
                .length()
        }
    }

    impl<KEY: SignatureKey> Decodable for RegisteredValidator<KEY> {
        fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
            let rlp = RegisteredValidatorRlp::decode(buf)?;
            rlp.try_into().map_err(|err| {
                tracing::error!("failed to parse canonicalized RegisteredValidator: {err:#}");
                alloy_rlp::Error::Custom("failed to parse canonicalized RegisteredValidator")
            })
        }
    }
}

/// Validator eligible for consensus participation.
/// Guaranteed to have a Schnorr key and a BLS or an SLH-DSA key, with valid registration
/// signatures. The post-quantum consensus key also needs the Ed448 key, which
/// [`AuthenticatedValidator::ensure_eligible`] checks.
/// This is a newtype wrapper around RegisteredValidator that guarantees authenticated=true.
#[derive(serde::Serialize, Clone, Debug, PartialEq, Eq)]
pub struct AuthenticatedValidator<KEY: SignatureKey>(RegisteredValidator<KEY>);

impl<'de, KEY: SignatureKey> Deserialize<'de> for AuthenticatedValidator<KEY> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let inner = RegisteredValidator::deserialize(deserializer)?;
        if !inner.authenticated {
            return Err(serde::de::Error::custom(
                "cannot deserialize unauthenticated validator as AuthenticatedValidator",
            ));
        }
        if !inner.has_consensus_key() {
            return Err(serde::de::Error::custom(
                "cannot deserialize validator without a consensus key as AuthenticatedValidator",
            ));
        }
        if inner.state_ver_key.is_none() {
            return Err(serde::de::Error::custom(
                "cannot deserialize validator without Schnorr key as AuthenticatedValidator",
            ));
        }
        Ok(AuthenticatedValidator(inner))
    }
}

impl<KEY: SignatureKey> AuthenticatedValidator<KEY> {
    pub fn into_inner(self) -> RegisteredValidator<KEY> {
        self.0
    }

    /// Checks that this validator can participate in consensus at `protocol_version`.
    ///
    /// Encodes only protocol-version-gated requirements; stake and delegation checks
    /// live in `select_active_validator_set`.
    ///
    /// The contract only checks the port of a p2p address, so the address is also
    /// checked with [`NetAddr::validate`]: one that fails it cannot be dialed.
    ///
    /// # Liveness during the CLIQUENET upgrade transition
    ///
    /// The active validator set for epoch N is selected at the epoch root header in
    /// epoch N-2, using that root header's protocol version (see `Fetcher::fetch`).
    /// When CLIQUENET activates at some epoch K, the roots for epochs K and K+1 are
    /// pre-CLIQUENET headers, so those active sets were selected without this filter
    /// and may include validators missing `x25519_key` or `p2p_addr`.
    ///
    /// In epochs K and K+1, the cliquenet network silently skips peers without
    /// connect info (no panic, no error), but they still count toward the quorum
    /// threshold. Liveness through the transition therefore requires the eligible
    /// subset of validators to hold >= 2/3 of total active stake. From epoch K+2
    /// onward, roots are post-CLIQUENET and this filter applies.
    ///
    /// Operators are warned at startup on the version immediately preceding
    /// NEW_PROTOCOL if their on-chain entry is missing network info.
    ///
    /// # The SLH-DSA and Ed448 keys
    ///
    /// From [`SLH_DSA_VERSION`] on, a validator also needs an SLH-DSA key and an Ed448 key,
    /// which name it together in a post-quantum stake table. The same
    /// two-epoch window applies: the sets for the first two epochs at that version were
    /// selected before it, so they may hold validators without one. Those epochs still sign
    /// with BLS: an epoch's signature scheme follows the keys of its stake table
    /// (`EpochMembership::signature_scheme`), not the protocol version.
    ///
    /// # The BLS key
    ///
    /// Below [`SLH_DSA_VERSION`] a stake table names its members by BLS key (see
    /// [`consensus_scheme`]), so a validator registered without one is not eligible there, at
    /// any version.
    pub fn ensure_eligible(&self, protocol_version: Version) -> Result<(), IneligibleValidator> {
        if protocol_version < SLH_DSA_VERSION && self.stake_table_key.is_none() {
            return Err(IneligibleValidator::MissingBlsKey);
        }
        if protocol_version < NEW_PROTOCOL_VERSION {
            return Ok(());
        }
        if self.x25519_key.is_none() {
            return Err(IneligibleValidator::MissingX25519Key);
        }
        let addr = self
            .p2p_addr
            .as_ref()
            .ok_or(IneligibleValidator::MissingP2pAddr)?;
        addr.validate()
            .map_err(|source| IneligibleValidator::InvalidP2pAddr {
                addr: addr.clone(),
                source,
            })?;
        if protocol_version >= SLH_DSA_VERSION {
            if self.slh_dsa_key.is_none() {
                return Err(IneligibleValidator::MissingSlhDsaKey);
            }
            if self.ed448_key.is_none() {
                return Err(IneligibleValidator::MissingEd448Key);
            }
        }
        Ok(())
    }

    pub fn state_ver_key(&self) -> &StateVerKey {
        self.0
            .state_ver_key
            .as_ref()
            .expect("AuthenticatedValidator invariant: state_ver_key is Some")
    }
}

impl AuthenticatedValidator<BLSPubKey> {
    /// The key that names this validator in a stake table of `scheme`, or `None` if it has no
    /// key of that scheme. The post-quantum form needs both its SLH-DSA and its Ed448 key.
    pub fn consensus_key(&self, scheme: SchemeId) -> Option<PubKey> {
        match scheme {
            SchemeId::Bls => self.stake_table_key.map(PubKey::Bls),
            SchemeId::SlhDsa => Some(PubKey::SlhDsa(HybridPubKey::new(
                self.slh_dsa_key?.into(),
                self.ed448_key?.into(),
            ))),
        }
    }
}

/// The scheme of the keys that name the validators of a stake table selected at
/// `protocol_version`: SLH-DSA from [`SLH_DSA_VERSION`] on, BLS below it.
pub fn consensus_scheme(protocol_version: Version) -> SchemeId {
    if protocol_version >= SLH_DSA_VERSION {
        SchemeId::SlhDsa
    } else {
        SchemeId::Bls
    }
}

impl<KEY: SignatureKey> std::ops::Deref for AuthenticatedValidator<KEY> {
    type Target = RegisteredValidator<KEY>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Debug, Error)]
#[error("Validator {0:#x} not authenticated (invalid registration signature)")]
pub struct UnauthenticatedValidatorError(pub Address);

/// Why [`AuthenticatedValidator::ensure_eligible`] keeps a validator out of the active set.
#[derive(Debug, Error)]
pub enum IneligibleValidator {
    #[error("missing x25519 key")]
    MissingX25519Key,
    #[error("missing p2p address")]
    MissingP2pAddr,
    #[error("missing SLH-DSA key")]
    MissingSlhDsaKey,
    #[error("missing Ed448 key")]
    MissingEd448Key,
    #[error("missing BLS key")]
    MissingBlsKey,
    #[error("invalid p2p address {addr:?}: {source}")]
    InvalidP2pAddr {
        addr: NetAddr,
        source: InvalidNetAddr,
    },
}

impl<KEY: SignatureKey> RegisteredValidator<KEY> {
    fn has_consensus_key(&self) -> bool {
        self.stake_table_key.is_some() || self.slh_dsa_key.is_some()
    }
}

impl<KEY: SignatureKey + Clone> TryFrom<&RegisteredValidator<KEY>> for AuthenticatedValidator<KEY> {
    type Error = UnauthenticatedValidatorError;

    fn try_from(v: &RegisteredValidator<KEY>) -> Result<Self, Self::Error> {
        if !v.authenticated || !v.has_consensus_key() || v.state_ver_key.is_none() {
            return Err(UnauthenticatedValidatorError(v.account));
        }
        Ok(AuthenticatedValidator(v.clone()))
    }
}

impl<KEY: SignatureKey> TryFrom<RegisteredValidator<KEY>> for AuthenticatedValidator<KEY> {
    type Error = UnauthenticatedValidatorError;

    fn try_from(v: RegisteredValidator<KEY>) -> Result<Self, Self::Error> {
        if !v.authenticated || !v.has_consensus_key() || v.state_ver_key.is_none() {
            return Err(UnauthenticatedValidatorError(v.account));
        }
        Ok(AuthenticatedValidator(v))
    }
}

impl<KEY: SignatureKey> From<AuthenticatedValidator<KEY>> for RegisteredValidator<KEY> {
    fn from(v: AuthenticatedValidator<KEY>) -> Self {
        v.into_inner()
    }
}

impl<KEY: SignatureKey> Committable for RegisteredValidator<KEY> {
    fn commit(&self) -> Commitment<Self> {
        let mut builder =
            RawCommitmentBuilder::new(&Self::tag()).fixed_size_field("account", &self.account);

        // Present-key layout is preserved for backwards compatibility; absent
        // keys use a distinct marker that can't collide with any present key.
        builder = match &self.stake_table_key {
            Some(key) => builder.var_size_field("stake_table_key", key.to_bytes().as_slice()),
            None => builder.constant_str("no_bls_key"),
        };

        // Present-key layout is preserved for backwards compatibility; absent
        // keys use a distinct marker that can't collide with any present key.
        builder = match &self.state_ver_key {
            Some(key) => builder.var_size_field("state_ver_key", &to_bytes!(key).unwrap()),
            None => builder.constant_str("no_schnorr_key"),
        };

        builder = builder
            .fixed_size_field("stake", &to_fixed_bytes(self.stake))
            .constant_str("commission")
            .u16(self.commission);

        // x25519_key and p2p_addr are included in the commitment only when set.
        // They are None until StakeTableV3 is deployed and the validator sets them.
        // This maintains backwards compatibility with pre-V3 commitments.
        if let Some(key) = &self.x25519_key {
            builder = builder.var_size_field("x25519_key", key.as_slice());
        }
        if let Some(addr) = &self.p2p_addr {
            builder = builder.var_size_field("p2p_addr", addr.unbracketed_string().as_bytes());
        }
        // Likewise, slh_dsa_key is None until StakeTableV4 is deployed and the validator sets it.
        if let Some(key) = &self.slh_dsa_key {
            builder = builder.var_size_field("slh_dsa_key", key.as_slice());
        }
        if let Some(key) = &self.ed448_key {
            builder = builder.var_size_field("ed448_key", key.as_slice());
        }

        builder = builder.constant_str("delegators");
        for (address, stake) in self.delegators.iter().sorted() {
            builder = builder
                .fixed_size_bytes(address)
                .fixed_size_bytes(&to_fixed_bytes(*stake));
        }

        // Backwards compatibility: don't change the commitment of *authenticated* validators
        if !self.authenticated {
            builder = builder.constant_str("unauthenticated");
        }

        builder.finalize()
    }

    fn tag() -> String {
        "VALIDATOR".to_string()
    }
}

#[derive(serde::Serialize, serde::Deserialize, std::hash::Hash, Clone, Debug, PartialEq, Eq)]
#[serde(bound(deserialize = ""))]
pub struct Delegator {
    pub address: Address,
    pub validator: Address,
    pub stake: U256,
}

/// Type for holding result sets matching epochs to stake tables.
pub type IndexedStake = (
    EpochNumber,
    (AuthenticatedValidatorMap, Option<RewardAmount>),
    Option<StakeTableHash>,
    SchemeId,
);

#[derive(Clone, derive_more::derive::Debug)]
pub struct Fetcher {
    /// Peers for catching up the stake table
    #[debug(skip)]
    pub(crate) peers: Arc<dyn StateCatchup>,
    /// Methods for stake table persistence.
    #[debug(skip)]
    pub(crate) persistence: Arc<Mutex<dyn MembershipPersistence>>,
    /// L1 provider
    #[cfg(feature = "node")]
    pub(crate) l1_client: L1Client,
    /// Verifiable `ChainConfig` holding contract address
    pub(crate) chain_config: Arc<Mutex<ChainConfig>>,
    #[cfg_attr(not(feature = "node"), allow(dead_code))]
    pub(crate) update_task: Arc<StakeTableUpdateTask>,
    pub(crate) initial_supply: Arc<RwLock<Option<U256>>>,
    /// The LC contract address, read once from the stake table contract.
    #[cfg(feature = "node")]
    pub(crate) lc_contract_address: Arc<OnceCell<Address>>,
}

#[derive(Debug, Default)]
pub(crate) struct StakeTableUpdateTask(pub(crate) Mutex<Option<JoinHandle<()>>>);

impl Drop for StakeTableUpdateTask {
    fn drop(&mut self) {
        if let Some(task) = self.0.get_mut().take() {
            task.abort();
        }
    }
}

// (log block number, log index)
pub type EventKey = (u64, u64);

#[derive(Clone, derive_more::From, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum StakeTableEvent {
    Register(ValidatorRegistered),
    RegisterV2(ValidatorRegisteredV2),
    Deregister(ValidatorExit),
    DeregisterV2(ValidatorExitV2),
    Delegate(Delegated),
    Undelegate(Undelegated),
    UndelegateV2(UndelegatedV2),
    KeyUpdate(ConsensusKeysUpdated),
    KeyUpdateV2(ConsensusKeysUpdatedV2),
    CommissionUpdate(CommissionUpdated),
    RegisterV3(ValidatorRegisteredV3),
    X25519KeyUpdate(X25519KeyUpdated),
    P2pAddrUpdate(P2pAddrUpdated),
    // The StakeTableV4 events.
    RegisterV4(ValidatorRegisteredV4),
    SlhDsaKeyUpdate(SlhDsaKeyUpdated),
    KeyUpdateV4(ConsensusKeysUpdatedV4),
}

#[derive(Debug, Error)]
pub enum StakeTableError {
    #[error("Validator {0:#x} already registered")]
    AlreadyRegistered(Address),
    #[error("Validator {0:#x} not found")]
    ValidatorNotFound(Address),
    #[error("Delegator {0:#x} not found")]
    DelegatorNotFound(Address),
    #[error("BLS key already used: {0}")]
    BlsKeyAlreadyUsed(String),
    #[error("Insufficient stake to undelegate")]
    InsufficientStake,
    #[error("Event authentication failed: {0}")]
    AuthenticationFailed(String),
    #[error("No validators met the minimum criteria (non-zero stake and at least one delegator)")]
    NoValidValidators,
    #[error("Could not compute maximum stake from filtered validators")]
    MissingMaximumStake,
    #[error("Overflow when calculating minimum stake threshold")]
    MinimumStakeOverflow,
    #[error("Delegator {0:#x} has 0 stake")]
    ZeroDelegatorStake(Address),
    #[error("Delegation to validator {0:#x} overflows")]
    StakeOverflow(Address),
    #[error("Failed to hash stake table: {0}")]
    HashError(#[from] bincode::Error),
    #[error("Validator {0:#x} already exited and cannot be re-registered")]
    ValidatorAlreadyExited(Address),
    #[error("Validator {0:#x} has invalid commission {1}")]
    InvalidCommission(Address, u16),
    #[error("x25519 key already used: {0}")]
    X25519KeyAlreadyUsed(String),
    #[error("Invalid x25519 key: {0}")]
    InvalidX25519Key(String),
    /// The verifier could not run, so the proof is neither valid nor invalid.
    #[error("SLH-DSA proof could not be checked: {0}")]
    SlhDsaProofNotChecked(String),
    #[error("Stake table event decode error {0}")]
    StakeTableEventDecodeError(#[from] alloy::sol_types::Error),
    #[error("Stake table events sorting error: {0}")]
    EventSortingError(#[from] EventSortingError),
}

#[derive(Debug, Error)]
pub enum ExpectedStakeTableError {
    #[error("Schnorr key already used: {0}")]
    SchnorrKeyAlreadyUsed(String),
    #[error("Invalid BLS key")]
    InvalidBlsKey,
    #[error("Invalid Schnorr key")]
    InvalidSchnorrKey,
    #[error("SLH-DSA key already used: {0}")]
    SlhDsaKeyAlreadyUsed(String),
    /// A proof of possession in a StakeTableV4 key update did not verify.
    #[error("Key update proof invalid: {0}")]
    InvalidKeyUpdateProof(String),
}

#[derive(Debug, Error)]
pub enum FetchRewardError {
    #[error("No stake table contract address found in chain config")]
    MissingStakeTableContract,

    #[error("Token address fetch failed: {0}")]
    TokenAddressFetch(#[source] alloy::contract::Error),

    #[error("Token Initialized event logs are empty")]
    MissingInitializedEvent,

    #[error("Transaction hash not found in Initialized event log: {init_log:?}")]
    MissingTransactionHash { init_log: Log },

    #[error("Block number not found in Initialized event log")]
    MissingBlockNumber,

    #[error("Transfer event query failed: {0}")]
    TransferEventQuery(#[source] alloy::contract::Error),

    #[error("No Transfer event found in the Initialized event block")]
    MissingTransferEvent,

    #[error("Division by zero {0}")]
    DivisionByZero(&'static str),

    #[error("Overflow {0}")]
    Overflow(&'static str),

    #[error("Contract call failed: {0}")]
    ContractCall(#[source] alloy::contract::Error),

    #[error("Rpc call failed: {0}")]
    Rpc(#[source] RpcError<TransportErrorKind>),

    #[error("Exceeded max block range scan ({0} blocks) while searching for Initialized event")]
    ExceededMaxScanRange(u64),

    #[error("Scanning for Initialized event failed: {0}")]
    ScanQueryFailed(#[source] alloy::contract::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum EventSortingError {
    #[error("Missing block number in log")]
    MissingBlockNumber,

    #[error("Missing log index in log")]
    MissingLogIndex,

    #[error("Invalid stake table event")]
    InvalidStakeTableEvent,
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use alloy::primitives::{Address, U256};
    use committable::Committable;
    use hotshot_types::{
        addr::NetAddr, light_client::StateVerKey, signature_key::BLSPubKey,
        traits::signature_key::SignatureKey, x25519,
    };

    use super::{AuthenticatedValidator, RegisteredValidator};

    /// Both x25519_key and p2p_addr must independently affect the commitment.
    #[test]
    fn test_commitment_changes_with_x25519_and_p2p_fields() {
        let base = RegisteredValidator::<BLSPubKey>::mock();
        assert!(base.x25519_key.is_none());
        assert!(base.p2p_addr.is_none());
        let commit_base = base.commit();

        let mut with_x25519 = base.clone();
        with_x25519.x25519_key = Some(x25519::PublicKey::try_from([42u8; 32].as_slice()).unwrap());
        let commit_x25519 = with_x25519.commit();

        let mut with_p2p = base.clone();
        with_p2p.p2p_addr = Some("127.0.0.1:8080".parse::<NetAddr>().unwrap());
        let commit_p2p = with_p2p.commit();

        assert_ne!(commit_base, commit_x25519);
        assert_ne!(commit_base, commit_p2p);
        assert_ne!(commit_x25519, commit_p2p);
    }

    #[test]
    fn test_commitment_of_ipv6_addr_is_frozen() {
        let p2p_addr: NetAddr = "[2001:db8::1]:9977".parse().unwrap();
        assert_eq!(p2p_addr.unbracketed_string(), "2001:db8::1:9977");

        let validator = RegisteredValidator::<BLSPubKey> {
            account: Address::repeat_byte(7),
            stake_table_key: Some(BLSPubKey::generated_from_seed_indexed([1u8; 32], 0).0),
            state_ver_key: Some(StateVerKey::default()),
            stake: U256::from(1000),
            commission: 500,
            delegators: HashMap::new(),
            authenticated: true,
            x25519_key: None,
            p2p_addr: Some(p2p_addr),
            slh_dsa_key: None,
            ed448_key: None,
        };
        assert_eq!(
            validator.commit().to_string(),
            "VALIDATOR~7K4UdfSAqHRUGHW6HvabPzbi7dnJxEbHfO66O3eO3Sbw"
        );
    }

    /// Unauthenticated validators must produce a different commitment than authenticated ones.
    /// This ensures validators with invalid signatures are distinguishable in the commitment tree.
    #[test]
    fn test_unauthenticated_validator_commitment_differs() {
        let account = Address::random();
        let stake_table_key = Some(BLSPubKey::generated_from_seed_indexed([1u8; 32], 0).0);
        let state_ver_key = Some(StateVerKey::default());
        let stake = U256::from(1000);
        let commission = 500u16;
        let delegators = HashMap::new();

        let authenticated = RegisteredValidator {
            account,
            stake_table_key,
            state_ver_key: state_ver_key.clone(),
            stake,
            commission,
            delegators: delegators.clone(),
            authenticated: true,
            x25519_key: None,
            p2p_addr: None,
            slh_dsa_key: None,
            ed448_key: None,
        };

        let unauthenticated = RegisteredValidator {
            account,
            stake_table_key,
            state_ver_key,
            stake,
            commission,
            delegators,
            authenticated: false,
            x25519_key: None,
            p2p_addr: None,
            slh_dsa_key: None,
            ed448_key: None,
        };

        let auth_commitment = authenticated.commit();
        let unauth_commitment = unauthenticated.commit();
        assert_ne!(
            auth_commitment.as_ref() as &[u8],
            unauth_commitment.as_ref() as &[u8]
        );
    }

    #[test]
    fn test_registered_validator_serde_roundtrip_with_none_key() {
        let v: RegisteredValidator<BLSPubKey> = RegisteredValidator {
            account: Address::random(),
            stake_table_key: None,
            state_ver_key: Some(StateVerKey::default()),
            stake: U256::from(42u64),
            commission: 1000,
            delegators: HashMap::new(),
            authenticated: false,
            x25519_key: None,
            p2p_addr: None,
            slh_dsa_key: None,
            ed448_key: None,
        };
        let json = serde_json::to_string(&v).unwrap();
        let v2: RegisteredValidator<BLSPubKey> = serde_json::from_str(&json).unwrap();
        assert_eq!(v, v2);
        assert!(v2.stake_table_key.is_none());
    }

    #[test]
    fn test_authenticated_try_from_rejects_none_key() {
        let v: RegisteredValidator<BLSPubKey> = RegisteredValidator {
            account: Address::random(),
            stake_table_key: None,
            state_ver_key: Some(StateVerKey::default()),
            stake: U256::from(1u64),
            commission: 0,
            delegators: HashMap::new(),
            authenticated: true,
            x25519_key: None,
            p2p_addr: None,
            slh_dsa_key: None,
            ed448_key: None,
        };
        assert!(AuthenticatedValidator::try_from(&v).is_err());
        assert!(AuthenticatedValidator::try_from(v).is_err());
    }

    #[test]
    fn test_authenticated_try_from_rejects_none_schnorr_key() {
        let v: RegisteredValidator<BLSPubKey> = RegisteredValidator {
            account: Address::random(),
            stake_table_key: Some(BLSPubKey::generated_from_seed_indexed([1u8; 32], 0).0),
            state_ver_key: None,
            stake: U256::from(1u64),
            commission: 0,
            delegators: HashMap::new(),
            authenticated: true,
            x25519_key: None,
            p2p_addr: None,
            slh_dsa_key: None,
            ed448_key: None,
        };
        assert!(AuthenticatedValidator::try_from(&v).is_err());
        assert!(AuthenticatedValidator::try_from(v).is_err());
    }

    #[test]
    fn test_commit_none_vs_some_differs() {
        let account = Address::random();
        let state_ver_key = Some(StateVerKey::default());
        let stake = U256::from(7u64);

        let with_key: RegisteredValidator<BLSPubKey> = RegisteredValidator {
            account,
            stake_table_key: Some(BLSPubKey::generated_from_seed_indexed([2u8; 32], 0).0),
            state_ver_key: state_ver_key.clone(),
            stake,
            commission: 100,
            delegators: HashMap::new(),
            authenticated: false,
            x25519_key: None,
            p2p_addr: None,
            slh_dsa_key: None,
            ed448_key: None,
        };
        let without_key: RegisteredValidator<BLSPubKey> = RegisteredValidator {
            account,
            stake_table_key: None,
            state_ver_key,
            stake,
            commission: 100,
            delegators: HashMap::new(),
            authenticated: false,
            x25519_key: None,
            p2p_addr: None,
            slh_dsa_key: None,
            ed448_key: None,
        };
        assert_ne!(
            with_key.commit().as_ref() as &[u8],
            without_key.commit().as_ref() as &[u8]
        );
    }

    #[test]
    fn test_commit_none_vs_some_schnorr_differs() {
        let account = Address::random();
        let stake_table_key = Some(BLSPubKey::generated_from_seed_indexed([3u8; 32], 0).0);
        let stake = U256::from(11u64);

        let with_schnorr: RegisteredValidator<BLSPubKey> = RegisteredValidator {
            account,
            stake_table_key,
            state_ver_key: Some(StateVerKey::default()),
            stake,
            commission: 100,
            delegators: HashMap::new(),
            authenticated: false,
            x25519_key: None,
            p2p_addr: None,
            slh_dsa_key: None,
            ed448_key: None,
        };
        let without_schnorr: RegisteredValidator<BLSPubKey> = RegisteredValidator {
            account,
            stake_table_key,
            state_ver_key: None,
            stake,
            commission: 100,
            delegators: HashMap::new(),
            authenticated: false,
            x25519_key: None,
            p2p_addr: None,
            slh_dsa_key: None,
            ed448_key: None,
        };
        assert_ne!(
            with_schnorr.commit().as_ref() as &[u8],
            without_schnorr.commit().as_ref() as &[u8]
        );
    }
}

#[cfg(all(test, feature = "rlp"))]
mod rlp_tests {
    use alloy_rlp::{Decodable, Encodable};
    use hotshot_types::{signature_key::BLSPubKey, traits::signature_key::StateSignatureKey};

    use super::*;

    #[test]
    fn test_registered_validator_round_trip() {
        let seed = [0; 32];
        let validator = RegisteredValidator {
            account: Address::random(),
            stake_table_key: Some(BLSPubKey::generated_from_seed_indexed(seed, 0).0),
            state_ver_key: Some(StateVerKey::generated_from_seed_indexed(seed, 0).0),
            stake: U256::MAX,
            commission: u16::MAX,
            delegators: [
                (Address::random(), U256::ZERO),
                (Address::random(), U256::MAX),
            ]
            .into_iter()
            .collect(),
            authenticated: true,
            x25519_key: Some(x25519::Keypair::generate().unwrap().public_key()),
            p2p_addr: Some(NetAddr::named("localhost", 8080)),
            slh_dsa_key: None,
            ed448_key: None,
        };

        let mut bytes = vec![];
        validator.encode(&mut bytes);
        assert_eq!(bytes.len(), validator.length());
        assert_eq!(
            validator,
            RegisteredValidator::decode(&mut bytes.as_slice()).unwrap()
        );
    }

    #[test]
    fn test_registered_validator_round_trip_empty() {
        let validator = RegisteredValidator::<BLSPubKey> {
            account: Address::random(),
            stake_table_key: None,
            state_ver_key: None,
            stake: U256::MAX,
            commission: u16::MAX,
            delegators: Default::default(),
            authenticated: true,
            x25519_key: None,
            p2p_addr: None,
            slh_dsa_key: None,
            ed448_key: None,
        };

        let mut bytes = vec![];
        validator.encode(&mut bytes);
        assert_eq!(bytes.len(), validator.length());
        assert_eq!(
            validator,
            RegisteredValidator::decode(&mut bytes.as_slice()).unwrap()
        );
    }

    #[test]
    fn test_registered_validator_round_canonical_order() {
        // Two hashmaps with different capacities are very likely to end up with a different
        // iteration order.
        let mut delegators1 = HashMap::with_capacity(100);
        let mut delegators2 = HashMap::with_capacity(10_000);
        for i in 0..100 {
            let delegator = Address::random();
            let amount = U256::from(i);
            delegators1.insert(delegator, amount);
            delegators2.insert(delegator, amount);
        }
        assert_eq!(delegators1, delegators2);
        assert_ne!(
            delegators1.iter().collect::<Vec<_>>(),
            delegators2.iter().collect::<Vec<_>>()
        );

        let validator1 = RegisteredValidator::<BLSPubKey> {
            account: Address::random(),
            stake_table_key: None,
            state_ver_key: None,
            stake: U256::MAX,
            commission: u16::MAX,
            delegators: delegators1,
            authenticated: true,
            x25519_key: None,
            p2p_addr: None,
            slh_dsa_key: None,
            ed448_key: None,
        };
        let validator2 = RegisteredValidator::<BLSPubKey> {
            delegators: delegators2,
            ..validator1.clone()
        };
        assert_eq!(validator1, validator2);

        let mut bytes1 = vec![];
        validator1.encode(&mut bytes1);
        assert_eq!(bytes1.len(), validator1.length());

        let mut bytes2 = vec![];
        validator2.encode(&mut bytes2);
        assert_eq!(bytes2.len(), validator2.length());

        assert_eq!(bytes1, bytes2);
        assert_eq!(
            validator1,
            RegisteredValidator::decode(&mut bytes2.as_slice()).unwrap()
        );
        assert_eq!(
            validator2,
            RegisteredValidator::decode(&mut bytes1.as_slice()).unwrap()
        );
    }
}
