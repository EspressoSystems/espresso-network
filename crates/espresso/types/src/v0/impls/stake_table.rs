use std::{
    cmp::{max, min},
    collections::{HashMap, HashSet},
    num::NonZeroU64,
    str::FromStr,
    time::{Duration, Instant},
};
#[cfg(feature = "node")]
use std::{future::Future, sync::Arc};

#[cfg(feature = "node")]
use alloy::{
    eips::{BlockId, BlockNumberOrTag},
    primitives::utils::format_ether,
    providers::Provider,
    rpc::types::Filter,
    sol_types::{SolEvent, SolEventInterface},
};
use alloy::{
    primitives::{Address, U256, address},
    rpc::types::Log,
};
#[cfg(feature = "node")]
use anyhow::bail;
use anyhow::{Context, ensure};
use ark_ec::AffineRepr;
use ark_serialize::CanonicalSerialize;
use ark_std::One;
#[cfg(any(feature = "node", test, feature = "testing"))]
use async_lock::Mutex as AsyncMutex;
#[cfg(feature = "node")]
use async_lock::RwLock as AsyncRwLock;
use bigdecimal::BigDecimal;
use committable::{Commitment, Committable, RawCommitmentBuilder};
#[cfg(feature = "node")]
use futures::FutureExt;
use futures::future::BoxFuture;
#[cfg(feature = "node")]
use hotshot_contract_adapter::sol_types::{
    EspToken::{self, EspTokenInstance},
    LightClientStateSol, LightClientV3, StakeTableV3,
};
use hotshot_contract_adapter::{
    sol_types::{
        EdOnBN254PointSol,
        StakeTableV3::{
            CommissionUpdated, ConsensusKeysUpdated, ConsensusKeysUpdatedV2, Delegated,
            P2pAddrUpdated, StakeTableV3Events, Undelegated, UndelegatedV2, ValidatorExit,
            ValidatorExitV2, ValidatorRegistered, ValidatorRegisteredV2, ValidatorRegisteredV3,
            X25519KeyUpdated,
        },
        StakeTableV4::{ConsensusKeysUpdatedV4, SlhDsaKeyUpdated, ValidatorRegisteredV4},
    },
    stake_table::{SlhDsaKeyBytes, StakeTableSolError},
};
#[cfg(feature = "node")]
use hotshot_types::light_client::LightClientState;
use hotshot_types::{
    addr::NetAddr,
    data::{EpochNumber, vid_disperse::VID_TARGET_TOTAL_STAKE},
    signature_key::{BLSPubKey, SchnorrPubKey},
    traits::signature_key::SignatureKey as _,
    x25519,
};
use humantime::format_duration;
use indexmap::IndexMap;
use itertools::Itertools;
use num_traits::{FromPrimitive, Zero};
use thiserror::Error;
#[cfg(feature = "node")]
use tokio::spawn;
use tokio::time::sleep;
#[cfg(feature = "node")]
use tracing::Instrument;
use vbs::version::Version;
use versions::CANONICAL_STAKE_TABLE_ORDER_VERSION;

#[cfg(feature = "node")]
use super::BackoffParams;
#[cfg(feature = "node")]
use super::L1Client;
#[cfg(feature = "node")]
use super::LcContractFinalizedState;
#[cfg(feature = "node")]
use super::l1::L1_FINALIZED_WAIT;
#[cfg(any(test, feature = "testing"))]
use super::v0_3::DAMembers;
use super::{
    Header,
    traits::StateCatchup,
    v0_3::{
        AuthenticatedValidator, ChainConfig, EventKey, Fetcher, MAX_VALIDATORS,
        RegisteredValidator, StakeTableEvent,
    },
};
#[cfg(feature = "node")]
use super::{traits::MembershipPersistence, v0_3::StakeTableUpdateTask};
#[cfg(feature = "node")]
use crate::traits::EventsPersistenceRead;
#[cfg(feature = "node")]
use crate::v0_1::L1Provider;
#[cfg(feature = "node")]
use crate::v0_3::{BLOCKS_PER_YEAR, INFLATION_RATE};
use crate::{
    v0_1::{ChainId, DECAF_CHAIN_ID, MAINNET_CHAIN_ID},
    v0_3::{
        COMMISSION_BASIS_POINTS, EventSortingError, ExpectedStakeTableError, FetchRewardError,
        MILLISECONDS_PER_YEAR, RewardAmount, StakeTableError,
    },
};

pub type RegisteredValidatorMap = IndexMap<Address, RegisteredValidator<BLSPubKey>>;
pub type AuthenticatedValidatorMap = IndexMap<Address, AuthenticatedValidator<BLSPubKey>>;

pub fn to_registered_validator_map(
    validators: &AuthenticatedValidatorMap,
) -> RegisteredValidatorMap {
    validators
        .iter()
        .map(|(addr, v)| (*addr, v.clone().into()))
        .collect()
}

pub type StakeTableHash = Commitment<StakeTableState>;

/// The result of applying a stake table event:
/// - `Ok(Ok(()))`: success
/// - `Ok(Err(...))`: expected error
/// - `Err(...)`: serious error
type ApplyEventResult<T> = Result<Result<T, ExpectedStakeTableError>, StakeTableError>;

/// Format the alloy Log RPC type in a way to make it easy to find the event in an explorer.
#[cfg_attr(not(feature = "node"), allow(dead_code))]
trait DisplayLog {
    fn display(&self) -> String;
}

impl DisplayLog for Log {
    fn display(&self) -> String {
        // These values are all unlikely to be missing because we only create Log variables by
        // fetching them from the RPC, so for simplicity we use defaults if the any of the values
        // are missing.
        let block = self.block_number.unwrap_or_default();
        let index = self.log_index.unwrap_or_default();
        let hash = self.transaction_hash.unwrap_or_default();
        format!("Log(block={block},index={index},transaction_hash={hash})")
    }
}

impl TryFrom<StakeTableV3Events> for StakeTableEvent {
    type Error = anyhow::Error;

    fn try_from(value: StakeTableV3Events) -> anyhow::Result<Self> {
        match value {
            StakeTableV3Events::ValidatorRegistered(v) => Ok(StakeTableEvent::Register(v)),
            StakeTableV3Events::ValidatorRegisteredV2(v) => Ok(StakeTableEvent::RegisterV2(v)),
            StakeTableV3Events::ValidatorRegisteredV3(v) => Ok(StakeTableEvent::RegisterV3(v)),
            StakeTableV3Events::ValidatorExit(v) => Ok(StakeTableEvent::Deregister(v)),
            StakeTableV3Events::ValidatorExitV2(v) => Ok(StakeTableEvent::DeregisterV2(v)),
            StakeTableV3Events::Delegated(v) => Ok(StakeTableEvent::Delegate(v)),
            StakeTableV3Events::Undelegated(v) => Ok(StakeTableEvent::Undelegate(v)),
            StakeTableV3Events::UndelegatedV2(v) => Ok(StakeTableEvent::UndelegateV2(v)),
            StakeTableV3Events::ConsensusKeysUpdated(v) => Ok(StakeTableEvent::KeyUpdate(v)),
            StakeTableV3Events::ConsensusKeysUpdatedV2(v) => Ok(StakeTableEvent::KeyUpdateV2(v)),
            StakeTableV3Events::CommissionUpdated(v) => Ok(StakeTableEvent::CommissionUpdate(v)),
            StakeTableV3Events::X25519KeyUpdated(v) => Ok(StakeTableEvent::X25519KeyUpdate(v)),
            StakeTableV3Events::P2pAddrUpdated(v) => Ok(StakeTableEvent::P2pAddrUpdate(v)),
            StakeTableV3Events::ExitEscrowPeriodUpdated(v) => Err(anyhow::anyhow!(
                "Unsupported StakeTableV3Events::ExitEscrowPeriodUpdated({v:?})"
            )),
            StakeTableV3Events::Initialized(v) => Err(anyhow::anyhow!(
                "Unsupported StakeTableV3Events::Initialized({v:?})"
            )),
            StakeTableV3Events::MaxCommissionIncreaseUpdated(v) => Err(anyhow::anyhow!(
                "Unsupported StakeTableV3Events::MaxCommissionIncreaseUpdated({v:?})"
            )),
            StakeTableV3Events::MinCommissionUpdateIntervalUpdated(v) => Err(anyhow::anyhow!(
                "Unsupported StakeTableV3Events::MinCommissionUpdateIntervalUpdated({v:?})"
            )),
            StakeTableV3Events::OwnershipTransferred(v) => Err(anyhow::anyhow!(
                "Unsupported StakeTableV3Events::OwnershipTransferred({v:?})"
            )),
            StakeTableV3Events::Paused(v) => Err(anyhow::anyhow!(
                "Unsupported StakeTableV3Events::Paused({v:?})"
            )),
            StakeTableV3Events::RoleAdminChanged(v) => Err(anyhow::anyhow!(
                "Unsupported StakeTableV3Events::RoleAdminChanged({v:?})"
            )),
            StakeTableV3Events::RoleGranted(v) => Err(anyhow::anyhow!(
                "Unsupported StakeTableV3Events::RoleGranted({v:?})"
            )),
            StakeTableV3Events::RoleRevoked(v) => Err(anyhow::anyhow!(
                "Unsupported StakeTableV3Events::RoleRevoked({v:?})"
            )),
            StakeTableV3Events::Unpaused(v) => Err(anyhow::anyhow!(
                "Unsupported StakeTableV3Events::Unpaused({v:?})"
            )),
            StakeTableV3Events::Upgraded(v) => Err(anyhow::anyhow!(
                "Unsupported StakeTableV3Events::Upgraded({v:?})"
            )),
            StakeTableV3Events::WithdrawalClaimed(v) => Err(anyhow::anyhow!(
                "Unsupported StakeTableV3Events::WithdrawalClaimed({v:?})"
            )),
            StakeTableV3Events::ValidatorExitClaimed(v) => Err(anyhow::anyhow!(
                "Unsupported StakeTableV3Events::ValidatorExitClaimed({v:?})"
            )),
            StakeTableV3Events::Withdrawal(v) => Err(anyhow::anyhow!(
                "Unsupported StakeTableV3Events::Withdrawal({v:?})"
            )),
            StakeTableV3Events::MetadataUriUpdated(v) => Err(anyhow::anyhow!(
                "Unsupported StakeTableV3Events::MetadataUriUpdated({v:?})"
            )),
            StakeTableV3Events::MinDelegateAmountUpdated(v) => Err(anyhow::anyhow!(
                "Unsupported StakeTableV3Events::MinDelegateAmountUpdated({v:?})"
            )),
        }
    }
}

/// Order decoded logs by their place on L1: block number, then index in the block.
#[cfg_attr(not(feature = "node"), allow(dead_code))]
fn sort_stake_table_events(
    event_logs: Vec<(StakeTableEvent, Log)>,
) -> Result<Vec<(EventKey, StakeTableEvent)>, EventSortingError> {
    let mut events: Vec<(EventKey, StakeTableEvent)> = Vec::new();

    let key = |log: &Log| -> Result<EventKey, EventSortingError> {
        let block_number = log
            .block_number
            .ok_or(EventSortingError::MissingBlockNumber)?;
        let log_index = log.log_index.ok_or(EventSortingError::MissingLogIndex)?;
        Ok((block_number, log_index))
    };

    for (event, log) in event_logs {
        events.push((key(&log)?, event));
    }

    events.sort_by_key(|(key, _)| *key);
    Ok(events)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct StakeTableState {
    validators: RegisteredValidatorMap,
    validator_exits: HashSet<Address>,
    used_bls_keys: HashSet<BLSPubKey>,
    used_schnorr_keys: HashSet<SchnorrPubKey>,
    used_x25519_keys: HashSet<x25519::PublicKey>,
    /// The SLH-DSA keys that have been on a validator record: those whose proof of possession
    /// verified. The contract also remembers keys with a failed proof, which never get here.
    used_slh_dsa_keys: HashSet<SlhDsaKeyBytes>,
}

#[cfg(feature = "rlp")]
mod stake_table_state_rlp {
    use alloy::primitives::FixedBytes;
    use alloy_rlp::{Decodable, Encodable, RlpDecodable, RlpEncodable};

    use super::*;

    #[derive(RlpEncodable, RlpDecodable)]
    #[rlp(trailing(canonical))]
    struct StakeTableStateRlp {
        validators: Vec<RegisteredValidator<BLSPubKey>>,
        validator_exits: Vec<Address>,
        used_bls_keys: Vec<Vec<u8>>,
        used_schnorr_keys: Vec<Vec<u8>>,
        used_x25519_keys: Vec<Vec<u8>>,
        // `None` for the empty set, so a state without SLH-DSA keys keeps the bytes it had before
        // the set existed. Decoding rejects an empty list.
        used_slh_dsa_keys: Option<Vec<FixedBytes<32>>>,
    }

    impl TryFrom<&StakeTableState> for StakeTableStateRlp {
        type Error = anyhow::Error;

        fn try_from(state: &StakeTableState) -> Result<Self, Self::Error> {
            // The HashSets of used keys do not have a canonical order, so we need to sort them to
            // make this format canonical.
            let mut validators = state.validators.values().cloned().collect::<Vec<_>>();
            validators.sort_by_key(|v| v.account);

            let mut validator_exits = state.validator_exits.iter().copied().collect::<Vec<_>>();
            validator_exits.sort();

            let mut used_bls_keys = state
                .used_bls_keys
                .iter()
                .map(bincode::serialize)
                .collect::<Result<Vec<_>, _>>()
                .context("serializing used_bls_keys")?;
            used_bls_keys.sort();

            let mut used_schnorr_keys = state
                .used_schnorr_keys
                .iter()
                .map(bincode::serialize)
                .collect::<Result<Vec<_>, _>>()
                .context("serializing used_schnorr_keys")?;
            used_schnorr_keys.sort();

            let mut used_x25519_keys = state
                .used_x25519_keys
                .iter()
                .map(bincode::serialize)
                .collect::<Result<Vec<_>, _>>()
                .context("serializing used_x25519_keys")?;
            used_x25519_keys.sort();

            let mut used_slh_dsa_keys = state
                .used_slh_dsa_keys
                .iter()
                .map(|key| FixedBytes::<32>::from(<[u8; 32]>::from(*key)))
                .collect::<Vec<_>>();
            used_slh_dsa_keys.sort();

            Ok(Self {
                validators,
                validator_exits,
                used_bls_keys,
                used_schnorr_keys,
                used_x25519_keys,
                used_slh_dsa_keys: (!used_slh_dsa_keys.is_empty()).then_some(used_slh_dsa_keys),
            })
        }
    }

    impl TryFrom<StakeTableStateRlp> for StakeTableState {
        type Error = anyhow::Error;

        fn try_from(state: StakeTableStateRlp) -> Result<Self, Self::Error> {
            ensure!(
                state
                    .used_slh_dsa_keys
                    .as_ref()
                    .is_none_or(|keys| !keys.is_empty()),
                "an empty used_slh_dsa_keys must be omitted"
            );
            Ok(Self {
                validators: state
                    .validators
                    .into_iter()
                    .map(|v| (v.account, v))
                    .collect(),
                validator_exits: state.validator_exits.into_iter().collect(),
                used_bls_keys: state
                    .used_bls_keys
                    .iter()
                    .map(|bytes| bincode::deserialize(bytes))
                    .collect::<Result<HashSet<_>, _>>()
                    .context("deserializing used_bls_keys")?,
                used_schnorr_keys: state
                    .used_schnorr_keys
                    .iter()
                    .map(|bytes| bincode::deserialize(bytes))
                    .collect::<Result<HashSet<_>, _>>()
                    .context("deserializing used_schnorr_keys")?,
                used_x25519_keys: state
                    .used_x25519_keys
                    .iter()
                    .map(|bytes| bincode::deserialize(bytes))
                    .collect::<Result<HashSet<_>, _>>()
                    .context("deserializing used_x25519_keys")?,
                used_slh_dsa_keys: state
                    .used_slh_dsa_keys
                    .unwrap_or_default()
                    .into_iter()
                    .map(|key| SlhDsaKeyBytes::from(key.0))
                    .collect(),
            })
        }
    }

    impl Encodable for StakeTableState {
        fn encode(&self, out: &mut dyn alloy_rlp::BufMut) {
            StakeTableStateRlp::try_from(self)
                .expect("failed to canonicalize StakeTableState")
                .encode(out);
        }

        fn length(&self) -> usize {
            StakeTableStateRlp::try_from(self)
                .expect("failed to canonicalize StakeTableState")
                .length()
        }
    }

    impl Decodable for StakeTableState {
        fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
            let rlp = StakeTableStateRlp::decode(buf)?;
            rlp.try_into().map_err(|err| {
                tracing::error!("failed to parse canonical StakeTableState: {err:#}");
                alloy_rlp::Error::Custom("failed to parse canonical StakeTableState")
            })
        }
    }
}

impl Committable for StakeTableState {
    fn commit(&self) -> committable::Commitment<Self> {
        let mut builder = RawCommitmentBuilder::new(&Self::tag());

        for (_, validator) in self.validators.iter().sorted_by_key(|(a, _)| *a) {
            builder = builder.field("validator", validator.commit());
        }

        builder = builder.constant_str("used_bls_keys");
        for key in self.used_bls_keys.iter().sorted() {
            builder = builder.var_size_bytes(&key.to_bytes());
        }

        builder = builder.constant_str("used_schnorr_keys");
        for key in self
            .used_schnorr_keys
            .iter()
            .sorted_by(|a, b| a.to_affine().xy().cmp(&b.to_affine().xy()))
        {
            let mut schnorr_key_bytes = vec![];
            key.serialize_with_mode(&mut schnorr_key_bytes, ark_serialize::Compress::Yes)
                .unwrap();
            builder = builder.var_size_bytes(&schnorr_key_bytes);
        }

        // Only include used_x25519_keys when non-empty to preserve the pre-fast-finality commitment
        // value for stake tables that have no x25519 keys yet. Same pattern as x25519_key /
        // p2p_addr on RegisteredValidator. Backward compatibility is cross-checked by
        // REFERENCE_V4_HEADER_COMMITMENT in reference_tests.rs.
        if !self.used_x25519_keys.is_empty() {
            builder = builder.constant_str("used_x25519_keys");
            for key in self.used_x25519_keys.iter().sorted() {
                builder = builder.var_size_bytes(key.as_slice());
            }
        }

        // Likewise only when non-empty: the set is empty until the first StakeTableV4 event with
        // a valid SLH-DSA proof, and every commitment before it keeps its value.
        if !self.used_slh_dsa_keys.is_empty() {
            builder = builder.constant_str("used_slh_dsa_keys");
            for key in self.used_slh_dsa_keys.iter().sorted() {
                builder = builder.var_size_bytes(key.as_slice());
            }
        }

        builder = builder.constant_str("validator_exits");

        for key in self.validator_exits.iter().sorted() {
            builder = builder.fixed_size_bytes(&key.into_array());
        }

        builder.finalize()
    }

    fn tag() -> String {
        "STAKE_TABLE".to_string()
    }
}

impl StakeTableState {
    pub fn new(
        validators: RegisteredValidatorMap,
        validator_exits: HashSet<Address>,
        used_bls_keys: HashSet<BLSPubKey>,
        used_schnorr_keys: HashSet<SchnorrPubKey>,
        used_x25519_keys: HashSet<x25519::PublicKey>,
        used_slh_dsa_keys: HashSet<SlhDsaKeyBytes>,
    ) -> Self {
        Self {
            validators,
            validator_exits,
            used_bls_keys,
            used_schnorr_keys,
            used_x25519_keys,
            used_slh_dsa_keys,
        }
    }

    pub fn validators(&self) -> &RegisteredValidatorMap {
        &self.validators
    }

    pub fn into_validators(self) -> RegisteredValidatorMap {
        self.validators
    }

    pub fn used_bls_keys(&self) -> &HashSet<BLSPubKey> {
        &self.used_bls_keys
    }

    pub fn used_schnorr_keys(&self) -> &HashSet<SchnorrPubKey> {
        &self.used_schnorr_keys
    }

    pub fn used_x25519_keys(&self) -> &HashSet<x25519::PublicKey> {
        &self.used_x25519_keys
    }

    pub fn used_slh_dsa_keys(&self) -> &HashSet<SlhDsaKeyBytes> {
        &self.used_slh_dsa_keys
    }

    pub fn validator_exits(&self) -> &HashSet<Address> {
        &self.validator_exits
    }

    /// Applies a stake table event to this state.
    ///
    ///
    /// This function MUST NOT modify `self` if the event is invalid. All validation
    /// checks must be performed before any state modifications occur.
    pub fn apply_event(&mut self, event: StakeTableEvent) -> ApplyEventResult<()> {
        match event {
            StakeTableEvent::Register(ValidatorRegistered {
                account,
                blsVk,
                schnorrVk,
                commission,
            }) => {
                let stake_table_key = BLSPubKey::try_from(blsVk).ok();
                if stake_table_key.is_none() {
                    tracing::warn!(
                        ?account,
                        "registering unauthenticated validator (invalid BLS key)"
                    );
                }
                let state_ver_key = SchnorrPubKey::try_from(schnorrVk).ok();
                if state_ver_key.is_none() {
                    tracing::warn!(
                        ?account,
                        "registering unauthenticated validator (invalid Schnorr key)"
                    );
                }
                let authenticated = stake_table_key.is_some() && state_ver_key.is_some();

                if self.validator_exits.contains(&account) {
                    return Err(StakeTableError::ValidatorAlreadyExited(account));
                }

                let entry = self.validators.entry(account);
                if let indexmap::map::Entry::Occupied(_) = entry {
                    return Err(StakeTableError::AlreadyRegistered(account));
                }

                // Unparsable keys (`None`) are never deduped; the L1 contract
                // dedups by raw G2 bytes so distinct registrations are unique
                // on-chain regardless.
                if let Some(k) = stake_table_key.as_ref()
                    && self.used_bls_keys.contains(k)
                {
                    return Err(StakeTableError::BlsKeyAlreadyUsed(k.to_string()));
                }

                // The stake table v1 contract does *not* enforce that each schnorr key is only used once.
                // Unparsable schnorr keys (`None`) are not deduped.
                if let Some(k) = state_ver_key.as_ref()
                    && self.used_schnorr_keys.contains(k)
                {
                    return Ok(Err(ExpectedStakeTableError::SchnorrKeyAlreadyUsed(
                        k.to_string(),
                    )));
                }

                // All checks ok, applying changes
                if let Some(k) = stake_table_key.as_ref() {
                    self.used_bls_keys.insert(*k);
                }
                if let Some(k) = state_ver_key.as_ref() {
                    self.used_schnorr_keys.insert(k.clone());
                }

                entry.or_insert(RegisteredValidator {
                    account,
                    stake_table_key,
                    state_ver_key,
                    stake: U256::ZERO,
                    commission,
                    delegators: HashMap::new(),
                    authenticated,
                    x25519_key: None,
                    p2p_addr: None,
                    slh_dsa_key: None,
                });
            },

            StakeTableEvent::RegisterV2(ref reg) => {
                let (stake_table_key, state_ver_key, authenticated) = match reg.authenticate() {
                    Ok((bls, schnorr)) => (Some(bls), Some(schnorr), true),
                    Err(e) => {
                        tracing::warn!(
                            account = ?reg.account,
                            %e,
                            "registering unauthenticated validator",
                        );
                        (
                            BLSPubKey::try_from(reg.blsVK).ok(),
                            SchnorrPubKey::try_from(reg.schnorrVK).ok(),
                            false,
                        )
                    },
                };

                let ValidatorRegisteredV2 {
                    account,
                    commission,
                    ..
                } = reg;

                self.register(RegisteredValidator {
                    account: *account,
                    stake_table_key,
                    state_ver_key,
                    stake: U256::ZERO,
                    commission: *commission,
                    delegators: HashMap::new(),
                    authenticated,
                    x25519_key: None,
                    p2p_addr: None,
                    slh_dsa_key: None,
                })?;
            },

            StakeTableEvent::Deregister(ValidatorExit { validator })
            | StakeTableEvent::DeregisterV2(ValidatorExitV2 { validator, .. }) => {
                if !self.validators.contains_key(&validator) {
                    return Err(StakeTableError::ValidatorNotFound(validator));
                }

                // All checks ok, applying changes
                self.validator_exits.insert(validator);
                self.validators.shift_remove(&validator);
            },

            StakeTableEvent::Delegate(delegated) => {
                let Delegated {
                    delegator,
                    validator,
                    amount,
                } = delegated;

                // Check amount is not zero first
                if amount.is_zero() {
                    return Err(StakeTableError::ZeroDelegatorStake(delegator));
                }

                let val = self
                    .validators
                    .get_mut(&validator)
                    .ok_or(StakeTableError::ValidatorNotFound(validator))?;

                // The token supply keeps the events on L1 far from an overflow. Events from
                // elsewhere, such as those a server sends a light client, are not bound by it.
                let stake = val
                    .stake
                    .checked_add(amount)
                    .ok_or(StakeTableError::StakeOverflow(validator))?;
                let delegator_stake = val
                    .delegators
                    .get(&delegator)
                    .copied()
                    .unwrap_or_default()
                    .checked_add(amount)
                    .ok_or(StakeTableError::StakeOverflow(validator))?;

                // All checks ok, applying changes
                val.stake = stake;
                val.delegators.insert(delegator, delegator_stake);
            },

            StakeTableEvent::Undelegate(Undelegated {
                delegator,
                validator,
                amount,
            })
            | StakeTableEvent::UndelegateV2(UndelegatedV2 {
                delegator,
                validator,
                amount,
                ..
            }) => {
                let val = self
                    .validators
                    .get_mut(&validator)
                    .ok_or(StakeTableError::ValidatorNotFound(validator))?;

                if val.stake < amount {
                    tracing::warn!("validator_stake={}, amount={amount}", val.stake);
                    return Err(StakeTableError::InsufficientStake);
                }

                let delegator_stake = val
                    .delegators
                    .get_mut(&delegator)
                    .ok_or(StakeTableError::DelegatorNotFound(delegator))?;

                if *delegator_stake < amount {
                    tracing::warn!("delegator_stake={delegator_stake}, amount={amount}");
                    return Err(StakeTableError::InsufficientStake);
                }

                // Can unwrap because check above passed
                let new_delegator_stake = delegator_stake.checked_sub(amount).unwrap();

                // Can unwrap because check above passed
                // All checks ok, applying changes
                val.stake = val.stake.checked_sub(amount).unwrap();

                if new_delegator_stake.is_zero() {
                    val.delegators.remove(&delegator);
                } else {
                    *delegator_stake = new_delegator_stake;
                }
            },

            StakeTableEvent::KeyUpdate(update) => {
                let ConsensusKeysUpdated {
                    account,
                    blsVK,
                    schnorrVK,
                } = update;

                let Ok(stake_table_key) = BLSPubKey::try_from(blsVK) else {
                    return Ok(Err(ExpectedStakeTableError::InvalidBlsKey));
                };
                let Ok(state_ver_key) = SchnorrPubKey::try_from(schnorrVK) else {
                    return Ok(Err(ExpectedStakeTableError::InvalidSchnorrKey));
                };

                if !self.validators.contains_key(&account) {
                    return Err(StakeTableError::ValidatorNotFound(account));
                }

                if self.used_bls_keys.contains(&stake_table_key) {
                    return Err(StakeTableError::BlsKeyAlreadyUsed(
                        stake_table_key.to_string(),
                    ));
                }

                // The stake table v1 contract does *not* enforce that each schnorr key is only used once,
                // therefore it's possible to have multiple validators with the same schnorr key.
                if self.used_schnorr_keys.contains(&state_ver_key) {
                    return Ok(Err(ExpectedStakeTableError::SchnorrKeyAlreadyUsed(
                        state_ver_key.to_string(),
                    )));
                }

                // All checks ok, applying changes
                self.used_bls_keys.insert(stake_table_key);
                self.used_schnorr_keys.insert(state_ver_key.clone());
                // Can unwrap because check above passed
                let validator = self.validators.get_mut(&account).unwrap_or_else(|| {
                    panic!("validator {account} must exist after contains_key check")
                });
                validator.stake_table_key = Some(stake_table_key);
                validator.state_ver_key = Some(state_ver_key);
                // V1 contract verified BLS POP at submission; no off-chain sig to re-check.
                validator.authenticated = true;
            },

            StakeTableEvent::KeyUpdateV2(update) => {
                // `validate_event` pre-filters auth failures during live fetch;
                // on replay an unparsable key is a soft skip, other failures are fatal.
                let (stake_table_key, state_ver_key) = match update.authenticate() {
                    Ok(parsed) => parsed,
                    Err(StakeTableSolError::InvalidBlsKey) => {
                        return Ok(Err(ExpectedStakeTableError::InvalidBlsKey));
                    },
                    Err(StakeTableSolError::InvalidSchnorrKey) => {
                        return Ok(Err(ExpectedStakeTableError::InvalidSchnorrKey));
                    },
                    Err(e) => {
                        return Err(StakeTableError::AuthenticationFailed(e.to_string()));
                    },
                };

                let ConsensusKeysUpdatedV2 { account, .. } = update;

                if !self.validators.contains_key(&account) {
                    return Err(StakeTableError::ValidatorNotFound(account));
                }

                // The stake table contract enforces that each bls key is only used once.
                if self.used_bls_keys.contains(&stake_table_key) {
                    return Err(StakeTableError::BlsKeyAlreadyUsed(
                        stake_table_key.to_string(),
                    ));
                }

                if self.used_schnorr_keys.contains(&state_ver_key) {
                    return Ok(Err(ExpectedStakeTableError::SchnorrKeyAlreadyUsed(
                        state_ver_key.to_string(),
                    )));
                }

                // All checks ok, applying changes
                self.used_bls_keys.insert(stake_table_key);
                self.used_schnorr_keys.insert(state_ver_key.clone());

                // Can unwrap because check above passed
                let validator = self.validators.get_mut(&account).unwrap_or_else(|| {
                    panic!("validator {account} must exist after contains_key check")
                });
                validator.stake_table_key = Some(stake_table_key);
                validator.state_ver_key = Some(state_ver_key);
                validator.authenticated = true;
            },

            StakeTableEvent::CommissionUpdate(CommissionUpdated {
                validator,
                newCommission,
                ..
            }) => {
                // NOTE: Commission update events are supported only in protocol
                // version V4 and stake table contract V2.
                if newCommission > COMMISSION_BASIS_POINTS {
                    return Err(StakeTableError::InvalidCommission(validator, newCommission));
                }

                // NOTE: currently we are not enforcing changes to the
                // commission increase rates and leave this enforcement to the
                // stake table contract.
                let val = self
                    .validators
                    .get_mut(&validator)
                    .ok_or(StakeTableError::ValidatorNotFound(validator))?;
                val.commission = newCommission;
            },

            StakeTableEvent::RegisterV3(ref reg) => {
                let (stake_table_key, state_ver_key, authenticated) = match reg.authenticate() {
                    Ok((bls, schnorr)) => (Some(bls), Some(schnorr), true),
                    Err(e) => {
                        tracing::warn!(
                            account = ?reg.account,
                            %e,
                            "registering unauthenticated validator",
                        );
                        (
                            BLSPubKey::try_from(reg.blsVK).ok(),
                            SchnorrPubKey::try_from(reg.schnorrVK).ok(),
                            false,
                        )
                    },
                };

                let ValidatorRegisteredV3 {
                    account,
                    commission,
                    x25519Key,
                    p2pAddr,
                    ..
                } = reg;

                let x25519_key = parse_x25519_key(x25519Key.0)
                    .inspect_err(|e| tracing::warn!(%e, ?account, "Invalid x25519 key"))
                    .ok();

                let p2p_addr = parse_p2p_addr(p2pAddr, account);

                self.register(RegisteredValidator {
                    account: *account,
                    stake_table_key,
                    state_ver_key,
                    stake: U256::ZERO,
                    commission: *commission,
                    delegators: HashMap::new(),
                    authenticated,
                    x25519_key,
                    p2p_addr,
                    slh_dsa_key: None,
                })?;
            },

            StakeTableEvent::X25519KeyUpdate(X25519KeyUpdated {
                validator,
                x25519Key,
            }) => {
                let val = self
                    .validators
                    .get_mut(&validator)
                    .ok_or(StakeTableError::ValidatorNotFound(validator))?;

                let x25519_key = parse_x25519_key(x25519Key.0)
                    .inspect_err(|e| tracing::warn!(%e, ?validator, "Invalid x25519 key"))
                    .ok();

                if let Some(key) = x25519_key {
                    if self.used_x25519_keys.contains(&key) {
                        return Err(StakeTableError::X25519KeyAlreadyUsed(key.to_string()));
                    }
                    self.used_x25519_keys.insert(key);
                }
                val.x25519_key = x25519_key;
            },

            StakeTableEvent::P2pAddrUpdate(P2pAddrUpdated {
                validator,
                ref p2pAddr,
            }) => {
                let val = self
                    .validators
                    .get_mut(&validator)
                    .ok_or(StakeTableError::ValidatorNotFound(validator))?;

                match p2pAddr.parse::<NetAddr>() {
                    Ok(addr) => val.p2p_addr = Some(addr),
                    Err(e) => {
                        tracing::warn!(%e, validator = ?validator, "Failed to parse p2p addr");
                        val.p2p_addr = None;
                    },
                }
            },

            StakeTableEvent::RegisterV4(ref reg) => self.register_v4(reg)?,
            StakeTableEvent::SlhDsaKeyUpdate(ref update) => {
                return self.update_slh_dsa_key(update);
            },
            StakeTableEvent::KeyUpdateV4(ref update) => return self.update_keys_v4(update),
        }

        Ok(Ok(()))
    }

    /// Register a validator of StakeTableV4: a Schnorr key and an SLH-DSA key, no BLS key.
    ///
    /// The contract checks neither proof, and a registration cannot be dropped because later
    /// events name the account. So a failed Schnorr proof registers the validator
    /// unauthenticated, as for `RegisterV3`, and a failed SLH-DSA proof or a used SLH-DSA key
    /// registers it without an SLH-DSA key. `SlhDsaKeyUpdated` can set another key later: the
    /// contract has marked this one used.
    fn register_v4(&mut self, reg: &ValidatorRegisteredV4) -> Result<(), StakeTableError> {
        let ValidatorRegisteredV4 {
            account,
            commission,
            x25519Key,
            p2pAddr,
            ..
        } = reg;

        let (state_ver_key, authenticated) = match reg.authenticate_schnorr() {
            Ok(schnorr) => (Some(schnorr), true),
            Err(e) => {
                tracing::warn!(?account, %e, "registering unauthenticated validator");
                let key = EdOnBN254PointSol::from(reg.schnorrVK.clone());
                (SchnorrPubKey::try_from(key).ok(), false)
            },
        };

        let slh_dsa_key = self.unused_slh_dsa_key(account, reg.authenticate_slh_dsa())?;

        let x25519_key = parse_x25519_key(x25519Key.0)
            .inspect_err(|e| tracing::warn!(%e, ?account, "Invalid x25519 key"))
            .ok();
        let p2p_addr = parse_p2p_addr(p2pAddr, account);

        self.register(RegisteredValidator {
            account: *account,
            stake_table_key: None,
            state_ver_key,
            stake: U256::ZERO,
            commission: *commission,
            delegators: HashMap::new(),
            authenticated,
            x25519_key,
            p2p_addr,
            slh_dsa_key,
        })
    }

    /// Put a newly registered validator on record and mark its keys used.
    ///
    /// `validator` holds the keys its registration event carries, authenticated or not. An exited
    /// or registered account, a used BLS key and a used x25519 key are fatal: the contract
    /// rejects them. A used Schnorr key registers the validator unauthenticated, see
    /// [`unused_schnorr_key`].
    fn register(
        &mut self,
        mut validator: RegisteredValidator<BLSPubKey>,
    ) -> Result<(), StakeTableError> {
        let account = validator.account;

        if self.validator_exits.contains(&account) {
            return Err(StakeTableError::ValidatorAlreadyExited(account));
        }

        if self.validators.contains_key(&account) {
            return Err(StakeTableError::AlreadyRegistered(account));
        }

        // Unparsable keys aren't deduped, parsable ones are whether or not the signature
        // verified. The L1 contract dedups by raw G2 bytes.
        if let Some(k) = validator.stake_table_key.as_ref()
            && self.used_bls_keys.contains(k)
        {
            return Err(StakeTableError::BlsKeyAlreadyUsed(k.to_string()));
        }

        if let Some(k) = validator.x25519_key.as_ref()
            && self.used_x25519_keys.contains(k)
        {
            return Err(StakeTableError::X25519KeyAlreadyUsed(k.to_string()));
        }

        (validator.state_ver_key, validator.authenticated) = unused_schnorr_key(
            &self.used_schnorr_keys,
            &account,
            validator.state_ver_key.take(),
            validator.authenticated,
        );

        // All checks ok, applying changes
        self.used_bls_keys.extend(validator.stake_table_key);
        self.used_schnorr_keys
            .extend(validator.state_ver_key.clone());
        self.used_x25519_keys.extend(validator.x25519_key);
        self.used_slh_dsa_keys.extend(validator.slh_dsa_key);
        self.validators.insert(account, validator);
        Ok(())
    }

    /// The SLH-DSA key a registration puts on the record: none if its proof is invalid or the
    /// key is already used.
    ///
    /// A verifier that could not run says nothing about the proof, so that is fatal and never
    /// read as an invalid proof.
    fn unused_slh_dsa_key(
        &self,
        account: &Address,
        proof: Result<SlhDsaKeyBytes, StakeTableSolError>,
    ) -> Result<Option<SlhDsaKeyBytes>, StakeTableError> {
        match proof {
            Ok(key) if self.used_slh_dsa_keys.contains(&key) => {
                tracing::warn!(
                    ?account,
                    "registering validator without SLH-DSA key (key already used)"
                );
                Ok(None)
            },
            Ok(key) => Ok(Some(key)),
            Err(StakeTableSolError::InvalidSlhDsaSignature(e)) => {
                tracing::warn!(?account, %e, "registering validator without SLH-DSA key");
                Ok(None)
            },
            Err(e) => Err(StakeTableError::SlhDsaProofNotChecked(e.to_string())),
        }
    }

    /// Set the SLH-DSA key of a validator.
    ///
    /// The contract checks only the length of the proof, so any validator can emit an update
    /// whose proof fails. Such an update, or one with a used key, is skipped and changes nothing.
    fn update_slh_dsa_key(&mut self, update: &SlhDsaKeyUpdated) -> ApplyEventResult<()> {
        let slh_dsa_key = match update.authenticate() {
            Ok(key) => key,
            Err(err) => return failed_key_update(update.validator, err).map(Err),
        };
        let account = update.validator;

        if !self.validators.contains_key(&account) {
            return Err(StakeTableError::ValidatorNotFound(account));
        }

        if self.used_slh_dsa_keys.contains(&slh_dsa_key) {
            return Ok(Err(slh_dsa_key_already_used(&slh_dsa_key)));
        }

        // All checks ok, applying changes. The replaced key stays used, as on L1.
        self.used_slh_dsa_keys.insert(slh_dsa_key);
        let validator = self
            .validators
            .get_mut(&account)
            .unwrap_or_else(|| panic!("validator {account} must exist after contains_key check"));
        validator.slh_dsa_key = Some(slh_dsa_key);
        Ok(Ok(()))
    }

    /// Replace the Schnorr key and the SLH-DSA key of a validator, both or neither.
    ///
    /// A failed proof or a used key skips the event, as for `SlhDsaKeyUpdated`.
    fn update_keys_v4(&mut self, update: &ConsensusKeysUpdatedV4) -> ApplyEventResult<()> {
        let (state_ver_key, slh_dsa_key) = match update.authenticate() {
            Ok(keys) => keys,
            Err(err) => return failed_key_update(update.account, err).map(Err),
        };
        let account = update.account;

        if !self.validators.contains_key(&account) {
            return Err(StakeTableError::ValidatorNotFound(account));
        }

        if self.used_slh_dsa_keys.contains(&slh_dsa_key) {
            return Ok(Err(slh_dsa_key_already_used(&slh_dsa_key)));
        }

        if self.used_schnorr_keys.contains(&state_ver_key) {
            return Ok(Err(ExpectedStakeTableError::SchnorrKeyAlreadyUsed(
                state_ver_key.to_string(),
            )));
        }

        // All checks ok, applying changes. The replaced keys stay used, as on L1.
        self.used_schnorr_keys.insert(state_ver_key.clone());
        self.used_slh_dsa_keys.insert(slh_dsa_key);
        let validator = self
            .validators
            .get_mut(&account)
            .unwrap_or_else(|| panic!("validator {account} must exist after contains_key check"));
        validator.state_ver_key = Some(state_ver_key);
        validator.slh_dsa_key = Some(slh_dsa_key);
        validator.authenticated = true;
        Ok(Ok(()))
    }
}

/// Why a StakeTableV4 key update whose proofs did not verify is skipped.
///
/// A failed proof is what the bytes of the event decide, the same on every node, so the event
/// is skipped. A verifier that could not run says nothing about the proof, so that is fatal:
/// skipping the event would leave this node with other keys than a node that verified it.
fn failed_key_update(
    account: Address,
    err: StakeTableSolError,
) -> Result<ExpectedStakeTableError, StakeTableError> {
    tracing::warn!(?account, %err, "StakeTableV4 key update not authenticated");
    match err {
        StakeTableSolError::SlhDsaInternal(_) => {
            Err(StakeTableError::SlhDsaProofNotChecked(err.to_string()))
        },
        StakeTableSolError::InvalidSchnorrKey => Ok(ExpectedStakeTableError::InvalidSchnorrKey),
        StakeTableSolError::SchnorrSigDeserializationError(_)
        | StakeTableSolError::InvalidSchnorrSignature(_)
        | StakeTableSolError::InvalidSlhDsaSignature(_)
        | StakeTableSolError::InvalidBlsKey
        | StakeTableSolError::InvalidBlsSignature => Ok(
            ExpectedStakeTableError::InvalidKeyUpdateProof(err.to_string()),
        ),
    }
}

fn slh_dsa_key_already_used(key: &SlhDsaKeyBytes) -> ExpectedStakeTableError {
    ExpectedStakeTableError::SlhDsaKeyAlreadyUsed(alloy::hex::encode_prefixed(key.as_slice()))
}

/// Decode a network key from a stake table event.
///
/// The contract enforces canonical nonzero encodings, so an error here means a
/// contract bug. Callers degrade it to `None` instead of aborting (defense in
/// depth): the key only affects p2p networking, not consensus safety, so this
/// is preferred over halting stake table processing on every node. The zero
/// check is explicit because the Rust parser accepts the zero encoding.
fn parse_x25519_key(bytes: [u8; 32]) -> anyhow::Result<x25519::PublicKey> {
    ensure!(bytes != [0u8; 32], "zero key");
    Ok(x25519::PublicKey::try_from(bytes.as_slice())?)
}

/// The p2p address of a registration, or `None` if it does not parse. An empty one is a
/// validator that gave none.
fn parse_p2p_addr(p2p_addr: &str, account: &Address) -> Option<NetAddr> {
    p2p_addr
        .parse()
        .inspect_err(|e| {
            if !p2p_addr.is_empty() {
                tracing::warn!(%e, ?account, "Failed to parse p2p addr");
            }
        })
        .ok()
}

/// The Schnorr key a registration goes on record with, and whether it is authenticated.
///
/// The contract only remembers schnorr keys registered since its v2 upgrade, so a key from a v1
/// registration can be accepted on chain a second time. Decaf started on the v1 contract and
/// mainnet on v2, so only decaf has v1 registrations.
fn unused_schnorr_key(
    used: &HashSet<SchnorrPubKey>,
    account: &Address,
    key: Option<SchnorrPubKey>,
    authenticated: bool,
) -> (Option<SchnorrPubKey>, bool) {
    match key {
        Some(k) if used.contains(&k) => {
            tracing::warn!(
                ?account,
                schnorr_key = %k,
                "registering unauthenticated validator (schnorr key already used)"
            );
            (None, false)
        },
        key => (key, authenticated),
    }
}

pub fn validators_from_l1_events<I: Iterator<Item = StakeTableEvent>>(
    events: I,
) -> Result<(RegisteredValidatorMap, StakeTableHash), StakeTableError> {
    let mut state = StakeTableState::default();
    for event in events {
        match state.apply_event(event.clone()) {
            Ok(Ok(())) => {
                // Event successfully applied
            },
            Ok(Err(expected_err)) => {
                // Expected error, dont change the state
                tracing::warn!("Expected error while applying event {event:?}: {expected_err}");
            },
            Err(err) => {
                tracing::error!("Fatal error in applying event {event:?}: {err}");
                return Err(err);
            },
        }
    }
    let commit = state.commit();
    Ok((state.into_validators(), commit))
}

/// Select active validators
///
/// Filters out unauthenticated validator candidates, those without stake, and selects
/// the top [`MAX_VALIDATORS`] staked validators.
/// Returns a new AuthenticatedValidatorMap containing only the selected validators.
///
/// From [`CANONICAL_STAKE_TABLE_ORDER_VERSION`] on, the result depends only on the
/// candidates' contents, not on their registration order: equal stakes are ranked by
/// address, and the selected validators are listed by address.
pub(crate) fn select_active_validator_set(
    candidates: &RegisteredValidatorMap,
    protocol_version: Version,
) -> Result<AuthenticatedValidatorMap, StakeTableError> {
    let total_candidates = candidates.len();

    let mut valid_validators: AuthenticatedValidatorMap = candidates
        .iter()
        .filter_map(
            |(address, validator)| match AuthenticatedValidator::try_from(validator) {
                Err(e) => {
                    tracing::debug!("{e}");
                    None
                },
                Ok(cv) => {
                    if cv.delegators.is_empty() {
                        tracing::debug!("Validator {address:?} does not have any delegator");
                        return None;
                    }
                    if cv.stake.is_zero() {
                        tracing::debug!("Validator {address:?} does not have any stake");
                        return None;
                    }
                    if let Err(err) = cv.ensure_eligible(protocol_version) {
                        tracing::debug!(
                            ?address,
                            %err,
                            "Validator not eligible at protocol version {protocol_version}"
                        );
                        return None;
                    }
                    Some((*address, cv))
                },
            },
        )
        .collect();

    tracing::debug!(
        total_candidates,
        filtered = valid_validators.len(),
        "Filtered out invalid validators"
    );

    if valid_validators.is_empty() {
        tracing::warn!("Validator selection failed: no validators passed minimum criteria");
        return Err(StakeTableError::NoValidValidators);
    }

    if protocol_version >= CANONICAL_STAKE_TABLE_ORDER_VERSION {
        // In address order, the stable sort by stake below ranks equal stakes by
        // address, and the selected validators are listed by address. Certificate
        // signers are given by position in that list.
        valid_validators.sort_unstable_keys();
    }

    let maximum_stake = valid_validators.values().map(|v| v.stake).max().unwrap();

    let minimum_stake = maximum_stake
        .checked_div(U256::from(VID_TARGET_TOTAL_STAKE))
        .ok_or_else(|| {
            tracing::error!("Overflow while calculating minimum stake threshold");
            StakeTableError::MinimumStakeOverflow
        })?;

    let mut valid_stakers: Vec<_> = valid_validators
        .iter()
        .filter(|(_, v)| v.stake >= minimum_stake)
        .map(|(addr, v)| (*addr, v.stake))
        .collect();

    tracing::info!(
        count = valid_stakers.len(),
        "Number of validators above minimum stake threshold"
    );

    // Sort by stake (descending order)
    valid_stakers.sort_by_key(|(_, stake)| std::cmp::Reverse(*stake));

    if valid_stakers.len() > MAX_VALIDATORS {
        valid_stakers.truncate(MAX_VALIDATORS);
    }

    let selected_addresses: HashSet<_> = valid_stakers.iter().map(|(addr, _)| *addr).collect();
    let selected_validators: AuthenticatedValidatorMap = valid_validators
        .into_iter()
        .filter(|(address, _)| selected_addresses.contains(address))
        .collect();

    tracing::info!(
        final_count = selected_validators.len(),
        "Selected active validator set"
    );

    Ok(selected_validators)
}

#[derive(Clone, Debug)]
pub struct ValidatorSet {
    pub(crate) all_validators: RegisteredValidatorMap,
    pub(crate) active_validators: AuthenticatedValidatorMap,
    pub(crate) stake_table_hash: Option<StakeTableHash>,
    /// The protocol version at which `active_validators` was selected.
    pub(crate) protocol_version: Version,
}

impl ValidatorSet {
    /// Derive a validator set from a stake-table state at a given protocol version.
    pub fn from_state(
        state: &StakeTableState,
        protocol_version: Version,
    ) -> Result<Self, StakeTableError> {
        let active_validators = select_active_validator_set(state.validators(), protocol_version)?;
        Ok(Self {
            all_validators: state.validators().clone(),
            active_validators,
            stake_table_hash: Some(state.commit()),
            protocol_version,
        })
    }

    /// Derive a validator set directly from L1 events.
    pub fn from_l1_events<I: Iterator<Item = StakeTableEvent>>(
        events: I,
        protocol_version: Version,
    ) -> Result<Self, StakeTableError> {
        let (all_validators, stake_table_hash) = validators_from_l1_events(events)?;
        let active_validators = select_active_validator_set(&all_validators, protocol_version)?;
        Ok(Self {
            all_validators,
            active_validators,
            stake_table_hash: Some(stake_table_hash),
            protocol_version,
        })
    }

    /// All registered validators known when this set was derived.
    pub fn all_validators(&self) -> &RegisteredValidatorMap {
        &self.all_validators
    }

    /// Validators selected to participate in consensus at `protocol_version`.
    pub fn active_validators(&self) -> &AuthenticatedValidatorMap {
        &self.active_validators
    }

    /// Commitment of the underlying stake-table state, if known.
    pub fn stake_table_hash(&self) -> Option<StakeTableHash> {
        self.stake_table_hash
    }

    /// Protocol version at which the active set was selected.
    pub fn protocol_version(&self) -> Version {
        self.protocol_version
    }
}

impl std::fmt::Debug for StakeTableEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StakeTableEvent::Register(event) => write!(f, "Register({:?})", event.account),
            StakeTableEvent::RegisterV2(event) => write!(f, "RegisterV2({:?})", event.account),
            StakeTableEvent::Deregister(event) => write!(f, "Deregister({:?})", event.validator),
            StakeTableEvent::DeregisterV2(event) => {
                write!(f, "DeregisterV2({:?})", event.validator)
            },
            StakeTableEvent::Delegate(event) => write!(f, "Delegate({:?})", event.delegator),
            StakeTableEvent::Undelegate(event) => write!(f, "Undelegate({:?})", event.delegator),
            StakeTableEvent::UndelegateV2(event) => {
                write!(f, "UndelegateV2({:?})", event.delegator)
            },
            StakeTableEvent::KeyUpdate(event) => write!(f, "KeyUpdate({:?})", event.account),
            StakeTableEvent::KeyUpdateV2(event) => write!(f, "KeyUpdateV2({:?})", event.account),
            StakeTableEvent::CommissionUpdate(event) => {
                write!(f, "CommissionUpdate({:?})", event.validator)
            },
            StakeTableEvent::RegisterV3(event) => {
                write!(f, "RegisterV3({:?})", event.account)
            },
            StakeTableEvent::X25519KeyUpdate(event) => {
                write!(f, "X25519KeyUpdate({:?})", event.validator)
            },
            StakeTableEvent::P2pAddrUpdate(event) => {
                write!(f, "P2pAddrUpdate({:?})", event.validator)
            },
            StakeTableEvent::RegisterV4(event) => write!(f, "RegisterV4({:?})", event.account),
            StakeTableEvent::SlhDsaKeyUpdate(event) => {
                write!(f, "SlhDsaKeyUpdate({:?})", event.validator)
            },
            StakeTableEvent::KeyUpdateV4(event) => write!(f, "KeyUpdateV4({:?})", event.account),
        }
    }
}

/// ESP token initial supply on Espresso mainnet, in wei (18 decimals).
const MAINNET_INITIAL_SUPPLY_WEI: u128 = 3_590_000_000_000_000_000_000_000_000;
/// ESP token initial supply on the Decaf testnet, in wei (18 decimals).
const DECAF_INITIAL_SUPPLY_WEI: u128 = 10_000_000_000_000_000_000_000_000_000;

/// Attempts to persist a batch of fetched L1 events before giving up.
#[cfg_attr(not(feature = "node"), allow(dead_code))]
const STORE_EVENTS_ATTEMPTS: usize = 5;
/// Delay between those attempts.
#[cfg_attr(not(feature = "node"), allow(dead_code))]
const STORE_EVENTS_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Elapsed time between progress reports during an L1 event scan, checked between chunks.
#[cfg_attr(not(feature = "node"), allow(dead_code))]
const PROGRESS_INTERVAL: Duration = Duration::from_secs(30);

const MAINNET_STAKE_TABLE_CONTRACT: Address =
    address!("0xcef474d372b5b09defe2af187bf17338dc704451");
const DECAF_STAKE_TABLE_CONTRACT: Address = address!("0x40304fbe94d5e7d1492dd90c53a2d63e8506a037");

/// Returns the ESP token's initial supply for the stake table contracts where it is already known.
///
/// The initial supply is fixed at token deployment: `fetch_and_update_initial_supply` locates
/// the one-time `Initialized` event and the matching mint `Transfer` from `address(0)`, which
/// can only occur once and can never change afterwards. Hardcoding it for known deployments
/// removes the last L1 dependency on the epoch-root reward-calculation path, so a node whose
/// L1 connection is down can still compute block rewards.
///
/// Keyed on the stake table contract as well as the chain id, so that a redeploy invalidates
/// the entry: the lookup misses and the node falls back to fetching from L1. The contract
/// address alone is not a unique key, since the same address can be deployed on more than one
/// L1.
///
/// A wrong constant here has no local symptom: the node keeps computing rewards, just the
/// wrong ones, diverging from the rest of the network and losing consensus.
/// `assert_known_initial_supply_matches_l1` (below, in tests) guards against this by fetching
/// the value from L1 and comparing it to the constant.
fn known_initial_supply(chain_id: ChainId, stake_table_contract: Address) -> Option<U256> {
    if chain_id == MAINNET_CHAIN_ID && stake_table_contract == MAINNET_STAKE_TABLE_CONTRACT {
        Some(U256::from(MAINNET_INITIAL_SUPPLY_WEI))
    } else if chain_id == DECAF_CHAIN_ID && stake_table_contract == DECAF_STAKE_TABLE_CONTRACT {
        Some(U256::from(DECAF_INITIAL_SUPPLY_WEI))
    } else {
        None
    }
}

impl Fetcher {
    #[cfg(feature = "node")]
    pub fn new(
        peers: Arc<dyn StateCatchup>,
        persistence: Arc<AsyncMutex<dyn MembershipPersistence>>,
        l1_client: L1Client,
        chain_config: ChainConfig,
    ) -> Self {
        Self {
            peers,
            persistence,
            l1_client,
            chain_config: Arc::new(AsyncMutex::new(chain_config)),
            update_task: StakeTableUpdateTask(AsyncMutex::new(None)).into(),
            initial_supply: Arc::new(AsyncRwLock::new(None)),
            lc_contract_address: Arc::default(),
        }
    }

    /// The catchup provider the stake table catchup fetches from.
    pub fn peers(&self) -> &dyn StateCatchup {
        &*self.peers
    }

    #[cfg(feature = "node")]
    pub async fn spawn_update_loop(&self) {
        let mut update_task = self.update_task.0.lock().await;
        if update_task.is_none() {
            *update_task = Some(spawn(self.update_loop()));
        }
    }

    /// Periodically updates the stake table from the L1 contract.
    /// This function polls the finalized block number from the L1 client at an interval
    /// and fetches stake table from contract
    /// and updates the persistence
    #[cfg(feature = "node")]
    fn update_loop(&self) -> impl Future<Output = ()> + use<> {
        let span = tracing::warn_span!("Stake table update loop");
        let self_clone = self.clone();
        let state = self.l1_client.state.clone();
        let l1_retry = self.l1_client.options().l1_retry_delay;
        let update_delay = self.l1_client.options().stake_table_update_interval;
        let chain_config = self.chain_config.clone();

        async move {
            // Get the stake table contract address from the chain config.
            // This may not contain a stake table address if we are on a pre-epoch version.
            // It keeps retrying until the chain config is upgraded
            // after a successful upgrade to an epoch version.
            let stake_contract_address = loop {
                let contract = chain_config.lock().await.stake_table_contract;
                match contract {
                    Some(addr) => break addr,
                    None => {
                        tracing::debug!(
                            "Stake table contract address not found. Retrying in {l1_retry:?}...",
                        );
                    },
                }
                sleep(l1_retry).await;
            };

            // Begin the main polling loop
            loop {
                let finalized_block = loop {
                    let last_finalized = state.lock().await.last_finalized;
                    if let Some(block) = last_finalized {
                        break block;
                    }
                    tracing::debug!("Finalized block not yet available. Retrying in {l1_retry:?}",);
                    sleep(l1_retry).await;
                };

                tracing::debug!("Attempting to fetch stake table at L1 block {finalized_block:?}",);

                loop {
                    match self_clone
                        .fetch_and_store_stake_table_events(stake_contract_address, finalized_block)
                        .await
                    {
                        Ok(events) => {
                            tracing::info!(
                                "Successfully fetched and stored stake table events at \
                                 block={finalized_block:?}"
                            );
                            tracing::debug!("events={events:?}");
                            break;
                        },
                        Err(e) => {
                            tracing::error!(
                                "Error fetching stake table at block {finalized_block:?}. err= \
                                 {e:#}",
                            );
                            sleep(l1_retry).await;
                        },
                    }
                }

                tracing::debug!("Waiting {update_delay:?} before next stake table update...",);
                sleep(update_delay).await;
            }
        }
        .instrument(span)
    }

    /// Get `StakeTable` at specific l1 block height.
    /// This function fetches and processes various events (ValidatorRegistered, ValidatorExit,
    /// Delegated, Undelegated, and ConsensusKeysUpdated) within the block range from the
    /// contract's initialization block to the provided `to_block` value.
    /// Events are fetched in chunks and retries are implemented for failed requests.
    /// Only new events fetched from L1 are stored in persistence.
    #[cfg(feature = "node")]
    pub async fn fetch_and_store_stake_table_events(
        &self,
        contract: Address,
        to_block: u64,
    ) -> anyhow::Result<Vec<(EventKey, StakeTableEvent)>> {
        self.rescan_skipped_events(contract, to_block)
            .await
            .context("scanning L1 again for the events an older release skipped")?;

        let (read_l1_offset, persistence_events) = {
            let persistence_lock = self.persistence.lock().await;
            persistence_lock.load_events(0, to_block).await?
        };

        tracing::info!("loaded events from storage to_block={to_block:?}");

        // No need to fetch from contract
        // if persistence returns all the events that we need
        if let Some(EventsPersistenceRead::Complete) = read_l1_offset {
            return Ok(persistence_events);
        }

        let from_block = read_l1_offset
            .map(|read| match read {
                EventsPersistenceRead::UntilL1Block(block) => Ok(block + 1),
                EventsPersistenceRead::Complete => Err(anyhow::anyhow!(
                    "Unexpected state. offset is complete after returning early"
                )),
            })
            .transpose()?;

        ensure!(
            Some(to_block) >= from_block,
            "to_block {to_block:?} is less than from_block {from_block:?}"
        );

        tracing::info!(%to_block, from_block = ?from_block, "Fetching events from contract");

        let contract_events = Self::fetch_events_from_contract(
            self.l1_client.clone(),
            contract,
            from_block,
            to_block,
        )
        .await?;

        // Store only the new events fetched from L1 contract
        tracing::info!(
            "storing {} new events in storage to_block={to_block:?}",
            contract_events.len()
        );
        // A failed write discards the whole scan, which on a cold start is hours of refetching.
        // The SQL backend only retries serialization conflicts, not transient write failures.
        for attempt in 1..=STORE_EVENTS_ATTEMPTS {
            let result = {
                let persistence_lock = self.persistence.lock().await;
                persistence_lock
                    .store_events(to_block, contract_events.clone())
                    .await
            };
            match result {
                Ok(()) => break,
                Err(e) if attempt < STORE_EVENTS_ATTEMPTS => {
                    tracing::warn!(attempt, %e, "failed to store stake table events, retrying");
                    sleep(STORE_EVENTS_RETRY_DELAY).await;
                },
                Err(e) => return Err(e.context("storing stake table events")),
            }
        }

        let mut events = match from_block {
            Some(_) => persistence_events
                .into_iter()
                .chain(contract_events)
                .collect(),
            None => contract_events,
        };

        // There are no duplicates because the RPC returns all events,
        // which are stored directly in persistence as is.
        // However, this step is taken as a precaution.
        // The vector is already sorted above, so this should be fast.
        let len_before_dedup = events.len();
        events.dedup();
        let len_after_dedup = events.len();
        if len_before_dedup != len_after_dedup {
            tracing::warn!("Duplicate events found and removed. This should not normally happen.")
        }

        Ok(events)
    }

    /// Fetch the events that a release with an older [`Self::EVENT_SET_VERSION`] did not ask for
    /// in the blocks it scanned, and record that the stored scan covers the current event set.
    ///
    /// The scan cursor only moves forward, so without this a store that an older release took
    /// past a StakeTableV4 event lacks that event for good. A store that this release started,
    /// or scanned again already, is left alone.
    ///
    /// The event set is recorded only once the events are stored. A failure before that leaves
    /// the old event set, and the next call scans again.
    #[cfg(feature = "node")]
    async fn rescan_skipped_events(&self, contract: Address, to_block: u64) -> anyhow::Result<()> {
        let scan = self.persistence.lock().await.load_events_scan().await?;
        let Some(scan) = scan.filter(|scan| scan.event_set < Self::EVENT_SET_VERSION) else {
            return Ok(());
        };

        // Not at the head of the L1 provider: one that lags below the cursor may not have seen
        // the upgrade yet, and its answer would mark the store complete for good. At a block it
        // lacks, the call fails instead. Any block from the cursor on answers for the blocks
        // scanned, as a contract is not downgraded, and a provider without history is more
        // likely to serve the later one.
        let version_block = scan.last_l1_block.max(to_block);
        let events = if Self::emits_v4_events(&self.l1_client, contract, version_block).await {
            tracing::warn!(
                to_block = scan.last_l1_block,
                "the stored stake table events were scanned without the StakeTableV4 events, \
                 scanning every L1 block since the deployment of the contract again"
            );
            // From the deployment, not from the upgrade: the StakeTableV4 functions work from
            // the upgrade on, before `initializeV4` is called, so `Initialized(4)` does not
            // bound their events, and finding the upgrade itself reads as many blocks.
            Self::fetch_events_from_contract(
                self.l1_client.clone(),
                contract,
                None,
                scan.last_l1_block,
            )
            .await?
        } else {
            // The contract had no such event in the blocks scanned.
            Vec::new()
        };

        tracing::info!(
            events = events.len(),
            event_set = Self::EVENT_SET_VERSION,
            "the stored stake table events cover the current event set"
        );
        self.persistence
            .lock()
            .await
            .store_rescanned_events(Self::EVENT_SET_VERSION, events)
            .await
    }

    /// Whether `contract` is a StakeTableV4 or later at the L1 block `block`. Those emit the
    /// events that [`Self::EVENT_SET_VERSION`] 2 added.
    #[cfg(feature = "node")]
    async fn emits_v4_events(l1_client: &L1Client, contract: Address, block: u64) -> bool {
        const V4: u8 = 4;

        let stake_table = StakeTableV3::new(contract, l1_client.provider.clone());
        let options = l1_client.options();
        let version = retry(
            options.l1_retry_delay,
            options.l1_events_max_retry_duration,
            "stake table version",
            move || {
                let stake_table = stake_table.clone();
                Box::pin(async move {
                    stake_table
                        .getVersion()
                        .block(BlockId::number(block))
                        .call()
                        .await
                })
            },
        )
        .await;
        version.majorVersion >= V4
    }

    /// Validate a stake table event.
    ///
    /// Returns:
    /// - `Ok(true)` if the event is valid and should be processed
    /// - `Ok(false)` if the event should be skipped (non-fatal error)
    /// - `Err(StakeTableError)` if a fatal error occurs
    ///
    /// A StakeTableV4 event is kept whatever its proofs. `apply_event` checks them, so every
    /// node stores the same events and a proof that could not be checked here is checked again
    /// on the next replay.
    #[cfg_attr(not(feature = "node"), allow(dead_code))]
    fn validate_event(event: &StakeTableEvent, log: &Log) -> Result<bool, StakeTableError> {
        match event {
            StakeTableEvent::KeyUpdateV2(evt) => {
                if let Err(err) = evt.authenticate() {
                    tracing::warn!(
                        %err,
                        "Failed to authenticate ConsensusKeysUpdatedV2 event: {}",
                        log.display()
                    );
                    return Ok(false);
                }
            },
            StakeTableEvent::CommissionUpdate(evt)
                if evt.newCommission > COMMISSION_BASIS_POINTS =>
            {
                return Err(StakeTableError::InvalidCommission(
                    evt.validator,
                    evt.newCommission,
                ));
            },
            _ => {},
        }

        Ok(true)
    }

    /// Break a block range into fixed-size chunks.
    ///
    /// Both bounds of every chunk are inclusive. The chunks cover `from_block..=to_block` for
    /// every chunk size, also where `from_block + chunk_size` or `to_block + 1` is not a `u64`.
    #[cfg_attr(not(feature = "node"), allow(dead_code))]
    pub(crate) fn block_range_chunks(
        from_block: u64,
        to_block: u64,
        chunk_size: NonZeroU64,
    ) -> impl Iterator<Item = (u64, u64)> {
        let mut next = (from_block <= to_block).then_some(from_block);
        std::iter::from_fn(move || {
            let start = next?;
            let chunk_end = min(start.saturating_add(chunk_size.get() - 1), to_block);
            next = chunk_end.checked_add(1).filter(|start| *start <= to_block);
            Some((start, chunk_end))
        })
    }

    /// Break a block range into fixed-size chunks, highest first.
    ///
    /// Both bounds of every chunk are inclusive, as `eth_getLogs` treats them, so a chunk spans
    /// `chunk_size` blocks rather than `chunk_size + 1`.
    #[cfg_attr(not(feature = "node"), allow(dead_code))]
    fn block_range_chunks_rev(
        from_block: u64,
        to_block: u64,
        chunk_size: NonZeroU64,
    ) -> impl Iterator<Item = (u64, u64)> {
        let mut end = to_block;
        let mut exhausted = to_block < from_block;
        std::iter::from_fn(move || {
            if exhausted {
                return None;
            }
            let chunk_end = end;
            let chunk_start = max(from_block, chunk_end.saturating_sub(chunk_size.get() - 1));
            exhausted = chunk_start == from_block;
            end = chunk_start.saturating_sub(1);
            Some((chunk_start, chunk_end))
        })
    }

    /// Fetch all stake table events from L1
    #[cfg(feature = "node")]
    pub async fn fetch_events_from_contract(
        l1_client: L1Client,
        contract: Address,
        from_block: Option<u64>,
        to_block: u64,
    ) -> Result<Vec<(EventKey, StakeTableEvent)>, StakeTableError> {
        let stake_table_contract = StakeTableV3::new(contract, l1_client.provider.clone());
        let max_retry_duration = l1_client.options().l1_events_max_retry_duration;
        let retry_delay = l1_client.options().l1_retry_delay;
        // get the block number when the contract was initialized
        // to avoid fetching events from block number 0
        let from_block = match from_block {
            Some(block) => block,
            None => {
                let start = Instant::now();
                loop {
                    match stake_table_contract.initializedAtBlock().call().await {
                        Ok(init_block) => break init_block.to::<u64>(),
                        Err(err) => {
                            if start.elapsed() >= max_retry_duration {
                                panic!(
                                    "Failed to retrieve initial block after `{}`: {err}",
                                    format_duration(max_retry_duration)
                                );
                            }
                            tracing::warn!(%err, "Failed to retrieve initial block, retrying...");
                            sleep(retry_delay).await;
                        },
                    }
                }
            },
        };

        // To avoid making large RPC calls, divide the range into smaller chunks.
        // chunk size is from env "ESPRESSO_L1_EVENTS_MAX_BLOCK_RANGE
        // default value  is `10000` if env variable is not set
        let chunk_size = l1_client.options().l1_events_max_block_range;
        let chunks = Self::block_range_chunks(from_block, to_block, chunk_size);
        let scan_start = Instant::now();
        let mut last_report = Instant::now();

        let mut events = vec![];

        for (chunk, (from, to)) in chunks.enumerate() {
            let provider = l1_client.provider.clone();

            tracing::debug!(from, to, "fetch all stake table events in range");
            // fetch events
            // retry if the call to the provider to fetch the events fails
            let logs: Vec<Log> = retry(
                retry_delay,
                max_retry_duration,
                "stake table events fetch",
                move || {
                    let provider = provider.clone();

                    Box::pin(async move {
                        provider
                            .get_logs(&Self::events_filter(contract, from, to))
                            .await
                    })
                },
            )
            .await;

            events.extend(Self::decode_events(logs)?);

            // An up to date node fetches one chunk and finishes before the first report.
            if last_report.elapsed() >= PROGRESS_INTERVAL {
                last_report = Instant::now();
                tracing::info!(
                    target: "announce",
                    chunks = chunk + 1,
                    at_block = to,
                    to_block,
                    events = events.len(),
                    elapsed_secs = scan_start.elapsed().as_secs(),
                    "scanning stake table event history"
                );
            }
        }

        sort_stake_table_events(events).map_err(Into::into)
    }

    /// The version of the set of events that [`Self::events_filter`] asks for: 1 for the events
    /// up to StakeTableV3, 2 with the three that StakeTableV4 added.
    ///
    /// A store records the event set its scan covered. Raise this with every signature added to
    /// the filter: a store scanned for an older set lacks the new events below its cursor, and
    /// `rescan_skipped_events` has to learn where they can first appear.
    pub const EVENT_SET_VERSION: u32 = 2;

    /// The filter matching every stake table event the fetcher understands.
    #[cfg(feature = "node")]
    fn events_filter(contract: Address, from_block: u64, to_block: u64) -> Filter {
        Filter::new()
            .events([
                ValidatorRegistered::SIGNATURE,
                ValidatorRegisteredV2::SIGNATURE,
                ValidatorRegisteredV3::SIGNATURE,
                ValidatorExit::SIGNATURE,
                ValidatorExitV2::SIGNATURE,
                Delegated::SIGNATURE,
                Undelegated::SIGNATURE,
                UndelegatedV2::SIGNATURE,
                ConsensusKeysUpdated::SIGNATURE,
                ConsensusKeysUpdatedV2::SIGNATURE,
                CommissionUpdated::SIGNATURE,
                X25519KeyUpdated::SIGNATURE,
                P2pAddrUpdated::SIGNATURE,
                ValidatorRegisteredV4::SIGNATURE,
                SlhDsaKeyUpdated::SIGNATURE,
                ConsensusKeysUpdatedV4::SIGNATURE,
            ])
            .address(contract)
            .from_block(from_block)
            .to_block(to_block)
    }

    /// Decode logs, dropping the ones that fail authentication.
    #[cfg(feature = "node")]
    fn decode_events(logs: Vec<Log>) -> Result<Vec<(StakeTableEvent, Log)>, StakeTableError> {
        logs.into_iter()
            .filter_map(|log| Self::decode_event(log).transpose())
            .collect()
    }

    /// Decode and validate one log. None for a log that does not decode or that
    /// [`Self::validate_event`] does not keep.
    #[cfg(feature = "node")]
    fn decode_event(log: Log) -> Result<Option<(StakeTableEvent, Log)>, StakeTableError> {
        let event = match Self::decode_v4_event(&log)? {
            Some(event) => event,
            None => {
                let Ok(event) = StakeTableV3Events::decode_raw_log(log.topics(), &log.data().data)
                else {
                    return Ok(None);
                };
                event
                    .try_into()
                    .map_err(|_| EventSortingError::InvalidStakeTableEvent)?
            },
        };
        Ok(Self::validate_event(&event, &log)?.then_some((event, log)))
    }

    /// Decode the log of an event that only StakeTableV4 emits. None for any other log.
    ///
    /// The V4 bindings have their own copies of the V3 event types, so `StakeTableV4Events`
    /// cannot decode a log into the existing variants of `StakeTableEvent`. V4 emits the V3
    /// events unchanged, and those stay with the V3 bindings.
    ///
    /// A log with one of these signatures that does not decode is an error, not a dropped log:
    /// without the event this node would derive another stake table than a node that read it.
    #[cfg(feature = "node")]
    fn decode_v4_event(log: &Log) -> Result<Option<StakeTableEvent>, StakeTableError> {
        let topic0 = log.topic0();
        let decoded = if topic0 == Some(&ValidatorRegisteredV4::SIGNATURE_HASH) {
            ValidatorRegisteredV4::decode_log_data(log.data()).map(Into::into)
        } else if topic0 == Some(&SlhDsaKeyUpdated::SIGNATURE_HASH) {
            SlhDsaKeyUpdated::decode_log_data(log.data()).map(Into::into)
        } else if topic0 == Some(&ConsensusKeysUpdatedV4::SIGNATURE_HASH) {
            ConsensusKeysUpdatedV4::decode_log_data(log.data()).map(Into::into)
        } else {
            return Ok(None);
        };
        let event = decoded.inspect_err(|err| {
            tracing::error!(%err, "Failed to decode StakeTableV4 event: {}", log.display());
        })?;
        Ok(Some(event))
    }

    /// Fetch all stake table events in a single request.
    ///
    /// Unlike [`Self::fetch_events_from_contract`] this neither splits the range into chunks nor
    /// retries, so a provider that caps the block range or the result size fails immediately
    /// instead of after the retry budget expires. Callers that can fall back to the chunked
    /// fetcher use this to avoid paying for chunks against a provider that does not need them.
    #[cfg(feature = "node")]
    pub async fn try_fetch_events_from_contract(
        l1_client: L1Client,
        contract: Address,
        from_block: u64,
        to_block: u64,
    ) -> anyhow::Result<Vec<(EventKey, StakeTableEvent)>> {
        let logs = l1_client
            .provider
            .get_logs(&Self::events_filter(contract, from_block, to_block))
            .await?;
        Ok(sort_stake_table_events(Self::decode_events(logs)?)?)
    }

    // Only used by staking CLI which doesn't have persistence
    #[cfg(feature = "node")]
    pub async fn fetch_all_validators_from_contract(
        l1_client: L1Client,
        contract: Address,
        to_block: u64,
    ) -> anyhow::Result<(RegisteredValidatorMap, StakeTableHash)> {
        let events = Self::fetch_events_from_contract(l1_client, contract, None, to_block).await?;

        // Process the sorted events and return the resulting stake table.
        validators_from_l1_events(events.into_iter().map(|(_, e)| e))
            .context("failed to construct validators set from l1 events")
    }

    /// Returns the initial token supply, fetching it from L1 if not yet known.
    ///
    /// Known deployments resolve immediately via `known_initial_supply`, without touching the
    /// cache or L1. Unknown ones fall back to the cache, then an L1 fetch.
    #[cfg(feature = "node")]
    pub async fn initial_supply_or_fetch(&self) -> Result<U256, FetchRewardError> {
        if let Some(supply) = self.known_initial_supply().await {
            return Ok(supply);
        }

        // `fetch_and_update_initial_supply` needs a write lock, create temporary to drop lock
        let supply = *self.initial_supply.read().await;
        match supply {
            Some(supply) => Ok(supply),
            None => self.fetch_and_update_initial_supply().await,
        }
    }

    /// Returns the initial token supply, from the hardcoded table or the pre-populated cache.
    #[cfg(not(feature = "node"))]
    pub async fn initial_supply_or_fetch(&self) -> Result<U256, FetchRewardError> {
        if let Some(supply) = self.known_initial_supply().await {
            return Ok(supply);
        }

        Ok((*self.initial_supply.read().await).expect("initial supply pre-populated"))
    }

    /// Returns the hardcoded initial supply for the configured chain and stake table contract,
    /// if known.
    async fn known_initial_supply(&self) -> Option<U256> {
        let chain_config = *self.chain_config.lock().await;
        known_initial_supply(chain_config.chain_id, chain_config.stake_table_contract?)
    }

    /// Calculates the fixed block reward based on the token's initial supply,
    /// obtained via `initial_supply_or_fetch`.
    #[cfg(feature = "node")]
    pub async fn fetch_fixed_block_reward(&self) -> Result<RewardAmount, FetchRewardError> {
        let initial_supply = self.initial_supply_or_fetch().await?;

        let reward = ((initial_supply * U256::from(INFLATION_RATE)) / U256::from(BLOCKS_PER_YEAR))
            .checked_div(U256::from(COMMISSION_BASIS_POINTS))
            .ok_or(FetchRewardError::DivisionByZero(
                "COMMISSION_BASIS_POINTS is zero",
            ))?;

        Ok(RewardAmount(reward))
    }

    /// Fetches and updates the initial token supply.
    ///
    /// - Locates the `Initialized` event of the token contract (emitted only once).
    /// - Queries `Transfer` events in the same block, matching by transaction hash and
    ///   `from == address(0)` to find the initial mint.
    /// - If either step fails, the function aborts to prevent incorrect reward calculations.
    ///
    /// This avoids fetching transaction receipts, which may be unavailable on pruned L1 nodes.
    ///
    /// The ESP token contract itself does not expose the initialization block
    /// but the stake table contract does.
    /// The stake table contract is deployed after the token contract as it holds the token
    /// contract address. We use the stake table contract initialization block as a safe upper bound
    /// when scanning backwards for the token contract initialization event.
    #[cfg(feature = "node")]
    pub async fn fetch_and_update_initial_supply(&self) -> Result<U256, FetchRewardError> {
        tracing::info!("Fetching token initial supply");
        let chain_config = *self.chain_config.lock().await;

        let stake_table_contract = chain_config
            .stake_table_contract
            .ok_or(FetchRewardError::MissingStakeTableContract)?;

        let provider = self.l1_client.provider.clone();
        let stake_table = StakeTableV3::new(stake_table_contract, provider.clone());

        // Get the block number where the stake table was initialized
        // Stake table contract has the token contract address
        // so the token contract is deployed before the stake table contract
        let stake_table_init_block = stake_table
            .initializedAtBlock()
            .block(BlockId::finalized())
            .call()
            .await
            .map_err(FetchRewardError::ContractCall)?
            .to::<u64>();

        tracing::info!("stake table init block ={stake_table_init_block}");

        let token_address = stake_table
            .token()
            .block(BlockId::finalized())
            .call()
            .await
            .map_err(FetchRewardError::TokenAddressFetch)?;

        let token = EspToken::new(token_address, provider.clone());

        // Fetch the `Initialized` event (emitted once during token contract init).
        // Falls back to scanning over a fixed block range if the full-range query fails.
        let init_logs = token
            .Initialized_filter()
            .from_block(0u64)
            .to_block(BlockNumberOrTag::Finalized)
            .query()
            .await;

        let init_log = match init_logs {
            Ok(init_logs) => {
                if init_logs.is_empty() {
                    tracing::error!(
                        "Token Initialized event logs are empty. This should never happen"
                    );
                    return Err(FetchRewardError::MissingInitializedEvent);
                }

                let (_, init_log) = init_logs[0].clone();

                tracing::debug!(tx_hash = ?init_log.transaction_hash, "Found token `Initialized` event");
                init_log
            },
            Err(err) => {
                tracing::warn!(
                    "RPC returned error {err:?}. will fallback to scanning over fixed block range"
                );
                self.scan_token_contract_initialized_event_log(
                    stake_table_init_block,
                    token.clone(),
                )
                .await?
            },
        };

        let init_block = init_log
            .block_number
            .ok_or(FetchRewardError::MissingBlockNumber)?;

        let init_tx_hash =
            init_log
                .transaction_hash
                .ok_or_else(|| FetchRewardError::MissingTransactionHash {
                    init_log: init_log.clone().into(),
                })?;

        // Query Transfer events in the initialization block instead of fetching
        // the transaction receipt, which pruned L1 nodes may not have.
        // Match by transaction hash to scope to the exact initialization tx.
        let transfer_logs = token
            .Transfer_filter()
            .from_block(init_block)
            .to_block(init_block)
            .query()
            .await
            .map_err(FetchRewardError::TransferEventQuery)?;

        let (mint_transfer, _) = transfer_logs
            .iter()
            .find(|(transfer, log)| {
                log.transaction_hash == Some(init_tx_hash) && transfer.from == Address::ZERO
            })
            .ok_or(FetchRewardError::MissingTransferEvent)?;

        tracing::debug!("mint transfer event ={mint_transfer:?}");

        let initial_supply = mint_transfer.value;

        tracing::info!("Initial token amount: {} ESP", format_ether(initial_supply));

        let mut writer = self.initial_supply.write().await;
        *writer = Some(initial_supply);

        Ok(initial_supply)
    }

    /// Scans backwards in fixed-size block ranges to locate the `Initialized` event of the token contract.
    ///
    /// This is a fallback method used when querying the full block range for the `Initialized` event fails
    ///
    /// Starting from the stake table contract’s initialization block (which comes after the token contract
    /// is deployed), it scans in chunks (defined by `l1_events_max_block_range`) until it finds the event
    /// or until a maximum number of blocks (`MAX_BLOCKS_SCANNED`) is reached.
    #[cfg(feature = "node")]
    pub async fn scan_token_contract_initialized_event_log(
        &self,
        stake_table_init_block: u64,
        token: EspTokenInstance<L1Provider>,
    ) -> Result<Log, FetchRewardError> {
        let max_events_range = self.l1_client.options().l1_events_max_block_range;
        const MAX_BLOCKS_SCANNED: u64 = 200_000;

        let lowest_block = stake_table_init_block.saturating_sub(MAX_BLOCKS_SCANNED - 1);
        let chunks =
            Self::block_range_chunks_rev(lowest_block, stake_table_init_block, max_events_range);

        for (from_block, to_block) in chunks {
            let init_logs = token
                .Initialized_filter()
                .from_block(from_block)
                .to_block(to_block)
                .query()
                .await
                .map_err(FetchRewardError::ScanQueryFailed)?;

            if !init_logs.is_empty() {
                let (_, init_log) = init_logs[0].clone();
                tracing::info!(
                    from_block,
                    tx_hash = ?init_log.transaction_hash,
                    "Found token Initialized event during scan"
                );
                return Ok(init_log);
            }
        }

        tracing::error!(
            lowest_block,
            stake_table_init_block,
            "Exceeded maximum scan range while searching for token Initialized event"
        );
        Err(FetchRewardError::ExceededMaxScanRange(MAX_BLOCKS_SCANNED))
    }

    pub async fn update_chain_config(&self, header: &Header) -> anyhow::Result<()> {
        let chain_config = self.get_chain_config(header).await?;
        // update chain config
        *self.chain_config.lock().await = chain_config;

        Ok(())
    }

    /// The validator set of `epoch` at the L1 block that its root `header` names, with events from
    /// `source`.
    #[cfg(feature = "node")]
    pub async fn fetch(
        &self,
        epoch: EpochNumber,
        header: &Header,
        source: EventSource,
    ) -> anyhow::Result<ValidatorSet> {
        let Some(l1_finalized_block_info) = header.l1_finalized() else {
            bail!(
                "The epoch root for epoch {epoch} is missing the L1 finalized block info. This is \
                 a fatal error. Consensus is blocked and will not recover."
            );
        };

        // Selection runs at the epoch root header's protocol version: that header's
        // `next_stake_table_hash` was computed under the active-set rules in effect at the root,
        // so events spanning an upgrade are intentionally evaluated under the root's rules rather
        // than each event's wall-clock version.
        let l1_block = l1_finalized_block_info.number();
        match source {
            EventSource::StoredThenL1 => self.validator_set_at(l1_block, header.version()).await,
            EventSource::StoredOnly => {
                self.validator_set_from_stored_events(l1_block, header.version())
                    .await
            },
        }
    }

    /// The validator set from stake table events up to `l1_block`, selected under `version`.
    /// Events missing from storage are fetched from L1 and stored.
    #[cfg(feature = "node")]
    pub async fn validator_set_at(
        &self,
        l1_block: u64,
        version: Version,
    ) -> anyhow::Result<ValidatorSet> {
        let chain_config = *self.chain_config.lock().await;
        let Some(address) = chain_config.stake_table_contract else {
            bail!("No stake table contract address found in Chain config");
        };

        let events = match self
            .fetch_and_store_stake_table_events(address, l1_block)
            .await
            .map_err(GetStakeTablesError::L1ClientFetchError)
        {
            Ok(events) => events,
            Err(e) => {
                bail!("failed to fetch stake table events {e:?}");
            },
        };

        validator_set_from_events(events, version)
    }

    /// The validator set from the stored stake table events up to `l1_block`, selected under
    /// `version`. Makes no L1 request; errors when storage does not hold the events up to
    /// `l1_block`.
    #[cfg(feature = "node")]
    pub(crate) async fn validator_set_from_stored_events(
        &self,
        l1_block: u64,
        version: Version,
    ) -> anyhow::Result<ValidatorSet> {
        let (read, events) = self
            .persistence
            .lock()
            .await
            .load_events(0, l1_block)
            .await?;
        ensure!(
            read == Some(EventsPersistenceRead::Complete),
            "stored stake table events do not cover L1 block {l1_block} ({read:?})"
        );
        validator_set_from_events(events, version)
    }

    /// The LC contract's `finalizedState` at the L1 finalized block. The wait for that block and the
    /// contract reads are each bounded by `L1_FINALIZED_WAIT`; each call is retried, with a timeout.
    #[cfg(feature = "node")]
    pub async fn lc_contract_finalized_state(&self) -> anyhow::Result<LcContractFinalizedState> {
        let chain_config = *self.chain_config.lock().await;
        let Some(stake_table_contract) = chain_config.stake_table_contract else {
            bail!("No stake table contract address found in Chain config");
        };
        let block = self.l1_client.finalized_number_within_wait().await?;
        let request_timeout = self.l1_client.options().l1_request_timeout;
        let backoff = BackoffParams::default();
        let read = backoff.retry(self, move |this, _| {
            let this = *this;
            async move {
                let provider = this.l1_client.provider.clone();
                let lc_contract = *this
                    .lc_contract_address
                    .get_or_try_init(|| async {
                        tokio::time::timeout(
                            request_timeout,
                            StakeTableV3::new(stake_table_contract, provider.clone())
                                .lightClient()
                                .call(),
                        )
                        .await
                        .context("reading the LC contract address timed out")?
                        .context("failed to read the LC contract address")
                    })
                    .await?;
                tokio::time::timeout(
                    request_timeout,
                    LightClientV3::new(lc_contract, provider)
                        .finalizedState()
                        .block(BlockId::number(block))
                        .call(),
                )
                .await
                .context("reading finalizedState timed out")?
                .context("failed to read finalizedState")
            }
            .boxed()
        });
        let state = tokio::time::timeout(L1_FINALIZED_WAIT, read)
            .await
            .context("reading the LC contract exceeded the L1 wait")??;
        let state = LightClientState::from(LightClientStateSol::from(state));
        Ok(LcContractFinalizedState {
            height: state.block_height,
            block_comm_root: state.block_comm_root,
        })
    }

    /// Retrieve and verify `ChainConfig`
    // TODO move to appropriate object (Header?)
    pub(crate) async fn get_chain_config(&self, header: &Header) -> anyhow::Result<ChainConfig> {
        let chain_config = self.chain_config.lock().await;
        let peers = self.peers.clone();
        let header_cf = header.chain_config();
        if chain_config.commit() == header_cf.commit() {
            return Ok(*chain_config);
        }

        let cf = match header_cf.resolve() {
            Some(cf) => cf,
            None => peers
                .fetch_chain_config(header_cf.commit())
                .await
                .inspect_err(|err| {
                    tracing::error!("failed to get chain_config from peers. err: {err:?}");
                })?,
        };

        Ok(cf)
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn mock() -> Self {
        use crate::{mock, v0_1::NoStorage};
        let chain_config = ChainConfig::default();
        let l1 = L1Client::new(vec!["http://localhost:3331".parse().unwrap()])
            .expect("Failed to create L1 client");

        let peers = Arc::new(mock::MockStateCatchup::default());
        let persistence = NoStorage;

        Self::new(
            peers,
            Arc::new(AsyncMutex::new(persistence)),
            l1,
            chain_config,
        )
    }
}

/// Where the stake table events of a derived table come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(feature = "node")]
pub enum EventSource {
    /// Storage, then L1 for what storage lacks; fetched events are stored.
    StoredThenL1,
    /// Storage only; an error when it does not cover the L1 block.
    StoredOnly,
}

/// The validator set that `events`, ordered by L1 position, select under `version`.
#[cfg(feature = "node")]
fn validator_set_from_events(
    events: Vec<(EventKey, StakeTableEvent)>,
    version: Version,
) -> anyhow::Result<ValidatorSet> {
    // The source error stays in the chain so callers can downcast to `StakeTableError`.
    ValidatorSet::from_l1_events(events.into_iter().map(|(_, e)| e), version)
        .context("failed to construct stake table")
}

#[cfg_attr(not(feature = "node"), allow(dead_code))]
async fn retry<F, T, E>(
    retry_delay: Duration,
    max_duration: Duration,
    operation_name: &str,
    mut operation: F,
) -> T
where
    F: FnMut() -> BoxFuture<'static, Result<T, E>>,
    E: std::fmt::Display,
{
    let start = Instant::now();
    loop {
        match operation().await {
            Ok(result) => return result,
            Err(err) => {
                if start.elapsed() >= max_duration {
                    panic!(
                        r#"
                    Failed to complete operation `{operation_name}` after `{}`.
                    error: {err}


                    This might be caused by:
                    - The current block range being too large for your RPC provider.
                    - The event query returning more data than your RPC allows as
                      some RPC providers limit the number of events returned.
                    - RPC provider outage

                    Suggested solution:
                    - Reduce the value of the environment variable
                      `ESPRESSO_L1_EVENTS_MAX_BLOCK_RANGE` to query smaller ranges.
                    - Add multiple RPC providers
                    - Use a different RPC provider with higher rate limits."#,
                        format_duration(max_duration)
                    );
                }
                tracing::warn!(%err, "Retrying `{operation_name}` after error");
                sleep(retry_delay).await;
            },
        }
    }
}

/// Calculates the stake ratio `p` and reward rate `R(p)`.
///
/// The reward rate `R(p)` is defined as:
///
///     R(p) = {
///         0.03 / sqrt(2 * 0.01),         if 0 <= p <= 0.01
///         0.03 / sqrt(2 * p),            if 0.01 < p <= 1
///     }
///
pub fn calculate_proportion_staked_and_reward_rate(
    total_stake: &BigDecimal,
    total_supply: &BigDecimal,
) -> anyhow::Result<(BigDecimal, BigDecimal)> {
    if total_supply.is_zero() {
        return Err(anyhow::anyhow!("Total supply cannot be zero"));
    }

    let proportion_staked = total_stake / total_supply;

    if proportion_staked < BigDecimal::zero() || proportion_staked > BigDecimal::one() {
        return Err(anyhow::anyhow!("Stake ratio p must be in the range [0, 1]"));
    }

    let two = BigDecimal::from_u32(2).unwrap();
    let min_stake_ratio = BigDecimal::from_str("0.01")?;
    let numerator = BigDecimal::from_str("0.03")?;

    let denominator = (&two * (&proportion_staked).max(&min_stake_ratio))
        .sqrt()
        .context("Failed to compute sqrt in R(p)")?;

    let reward_rate = numerator / denominator;

    tracing::debug!("rp={reward_rate}");

    Ok((proportion_staked, reward_rate))
}

pub(crate) fn compute_block_reward(
    epoch: EpochNumber,
    total_supply: U256,
    total_stake: U256,
    avg_block_time_ms: u64,
) -> anyhow::Result<RewardAmount> {
    // Convert to BigDecimal for precision
    let total_stake_bd = BigDecimal::from_str(&total_stake.to_string())?;
    let total_supply_bd = BigDecimal::from_str(&(total_supply.to_string()))?;

    tracing::debug!(?epoch, "total_stake={total_stake}");
    tracing::debug!(?epoch, "total_supply_bd={total_supply_bd}");

    let (proportion, reward_rate) =
        calculate_proportion_staked_and_reward_rate(&total_stake_bd, &total_supply_bd)?;
    let inflation_rate = proportion * reward_rate;

    tracing::debug!(?epoch, "inflation_rate={inflation_rate:?}");

    let blocks_per_year = MILLISECONDS_PER_YEAR
        .checked_div(avg_block_time_ms.into())
        .context("avg_block_time_ms is zero")?;

    tracing::debug!(?epoch, "blocks_per_year={blocks_per_year:?}");

    ensure!(!blocks_per_year.is_zero(), "blocks per year is zero");
    let block_reward = (total_supply_bd * inflation_rate) / blocks_per_year;

    let block_reward_u256 = U256::from_str(&block_reward.round(0).to_string())?;

    Ok(block_reward_u256.into())
}

#[derive(Error, Debug)]
/// Error representing fail cases for retrieving the stake table.
#[cfg_attr(not(feature = "node"), allow(dead_code))]
enum GetStakeTablesError {
    #[error("Error fetching from L1: {0}")]
    L1ClientFetchError(anyhow::Error),
}

#[cfg(any(test, feature = "testing"))]
impl super::v0_3::StakeTable {
    /// Generate a `StakeTable` with `n` members.
    pub fn mock(n: u64) -> Self {
        use hotshot_types::PeerConfig;

        use super::SeqTypes;

        (0..n)
            .map(|_| PeerConfig::test_default())
            .collect::<Vec<PeerConfig<SeqTypes>>>()
            .into()
    }
}

#[cfg(any(test, feature = "testing"))]
impl DAMembers {
    /// Generate a `DaMembers` (alias committee) with `n` members.
    pub fn mock(n: u64) -> Self {
        use hotshot_types::PeerConfig;

        use super::SeqTypes;

        (0..n)
            .map(|_| PeerConfig::test_default())
            .collect::<Vec<PeerConfig<SeqTypes>>>()
            .into()
    }
}

#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use alloy::primitives::{Bytes, FixedBytes};
    use hotshot_contract_adapter::{
        sol_types::{EdOnBN254PointSol, G1PointSol, G2PointSol},
        stake_table::{
            StateSignatureSol, sign_address_bls, sign_address_schnorr, sign_address_slh_dsa,
        },
    };
    use hotshot_types::{
        light_client::StateKeyPair, signature_key::BLSKeyPair, slh_dsa::SlhDsaPrivKey,
    };
    use rand::{CryptoRng, Rng as _, RngCore};

    use super::*;

    // TODO: current tests are just sanity checks, we need more.

    #[derive(Debug, Clone)]
    pub struct TestValidator {
        pub account: Address,
        pub bls_vk: G2PointSol,
        pub schnorr_vk: EdOnBN254PointSol,
        pub commission: u16,
        pub bls_sig: G1PointSol,
        pub schnorr_sig: Bytes,
        pub x25519_key: [u8; 32],
        pub p2p_addr: String,
    }

    impl TestValidator {
        pub fn random() -> Self {
            Self::from_rng(&mut rand::thread_rng())
        }

        /// A validator whose account, commission and keys are drawn from `rng`, so that a
        /// seeded `rng` gives the same validators every time.
        pub fn from_rng<R: RngCore + CryptoRng>(rng: &mut R) -> Self {
            let mut account = [0u8; 20];
            rng.fill_bytes(&mut account);
            let commission = rng.gen_range(0..10000);
            Self::keys_from_rng(rng, Address::from(account), commission)
        }

        pub fn randomize_keys(&self) -> Self {
            Self::random_update_keys(self.account, self.commission)
        }

        pub fn random_update_keys(account: Address, commission: u16) -> Self {
            Self::keys_from_rng(&mut rand::thread_rng(), account, commission)
        }

        /// The validator registered under `account`, with keys drawn from `rng`.
        pub fn keys_from_rng<R: RngCore + CryptoRng>(
            mut rng: &mut R,
            account: Address,
            commission: u16,
        ) -> Self {
            let mut seed = [0u8; 32];
            rng.fill_bytes(&mut seed);
            let bls_key_pair = BLSKeyPair::generate(&mut rng);
            let bls_sig = sign_address_bls(&bls_key_pair, account);
            let schnorr_key_pair = StateKeyPair::generate_from_seed_indexed(seed, 0);
            let schnorr_sig = sign_address_schnorr(&schnorr_key_pair, account);
            let mut x25519_key = [0u8; 32];
            rng.fill_bytes(&mut x25519_key);
            Self {
                account,
                bls_vk: bls_key_pair.ver_key().to_affine().into(),
                schnorr_vk: schnorr_key_pair.ver_key().to_affine().into(),
                commission,
                bls_sig: bls_sig.into(),
                schnorr_sig: StateSignatureSol::from(schnorr_sig).into(),
                x25519_key,
                p2p_addr: "127.0.0.1:9000".to_string(),
            }
        }

        pub fn with_x25519_key(mut self, x25519_key: [u8; 32]) -> Self {
            self.x25519_key = x25519_key;
            self
        }

        pub fn with_p2p_addr(mut self, p2p_addr: impl Into<String>) -> Self {
            self.p2p_addr = p2p_addr.into();
            self
        }

        pub fn x25519_update(&self, x25519_key: [u8; 32]) -> StakeTableEvent {
            StakeTableEvent::X25519KeyUpdate(X25519KeyUpdated {
                validator: self.account,
                x25519Key: alloy::primitives::FixedBytes(x25519_key),
            })
        }

        pub fn p2p_update(&self, p2p_addr: impl Into<String>) -> StakeTableEvent {
            StakeTableEvent::P2pAddrUpdate(P2pAddrUpdated {
                validator: self.account,
                p2pAddr: p2p_addr.into(),
            })
        }
    }

    /// The registration of `validator` through StakeTableV4, with `slh_dsa_key` and its proof.
    ///
    /// Signing a proof needs the `openssl` feature of hotshot-types.
    pub fn register_v4(
        validator: &TestValidator,
        slh_dsa_key: &SlhDsaPrivKey,
    ) -> ValidatorRegisteredV4 {
        ValidatorRegisteredV4 {
            account: validator.account,
            schnorrVK: validator.schnorr_vk,
            commission: validator.commission,
            schnorrSig: validator.schnorr_sig.clone(),
            metadataUri: "dummy-meta".to_string(),
            x25519Key: FixedBytes(validator.x25519_key),
            p2pAddr: validator.p2p_addr.clone(),
            slhDsaVK: FixedBytes(slh_dsa_key_bytes(slh_dsa_key).into()),
            slhDsaSig: slh_dsa_proof(slh_dsa_key, validator.account),
        }
    }

    pub fn slh_dsa_key_update(validator: Address, slh_dsa_key: &SlhDsaPrivKey) -> SlhDsaKeyUpdated {
        SlhDsaKeyUpdated {
            validator,
            slhDsaVK: FixedBytes(slh_dsa_key_bytes(slh_dsa_key).into()),
            slhDsaSig: slh_dsa_proof(slh_dsa_key, validator),
        }
    }

    /// A rotation to the Schnorr key of `validator` and to `slh_dsa_key`.
    pub fn key_update_v4(
        validator: &TestValidator,
        slh_dsa_key: &SlhDsaPrivKey,
    ) -> ConsensusKeysUpdatedV4 {
        ConsensusKeysUpdatedV4 {
            account: validator.account,
            schnorrVK: validator.schnorr_vk,
            schnorrSig: validator.schnorr_sig.clone(),
            slhDsaVK: FixedBytes(slh_dsa_key_bytes(slh_dsa_key).into()),
            slhDsaSig: slh_dsa_proof(slh_dsa_key, validator.account),
        }
    }

    pub fn slh_dsa_key_bytes(key: &SlhDsaPrivKey) -> SlhDsaKeyBytes {
        let bytes: [u8; 32] = key.public_key().as_bytes().try_into().unwrap();
        bytes.into()
    }

    /// The proof of possession of `key` by `account`.
    pub fn slh_dsa_proof(key: &SlhDsaPrivKey, account: Address) -> Bytes {
        let signature = sign_address_slh_dsa(key, account).unwrap();
        signature.as_bytes().to_vec().into()
    }

    impl From<&TestValidator> for ValidatorRegistered {
        fn from(value: &TestValidator) -> Self {
            Self {
                account: value.account,
                blsVk: value.bls_vk,
                schnorrVk: value.schnorr_vk,
                commission: value.commission,
            }
        }
    }

    impl From<&TestValidator> for ValidatorRegisteredV2 {
        fn from(value: &TestValidator) -> Self {
            Self {
                account: value.account,
                blsVK: value.bls_vk,
                schnorrVK: value.schnorr_vk,
                commission: value.commission,
                blsSig: value.bls_sig.into(),
                schnorrSig: value.schnorr_sig.clone(),
                metadataUri: "dummy-meta".to_string(),
            }
        }
    }

    impl From<&TestValidator> for ValidatorRegisteredV3 {
        fn from(value: &TestValidator) -> Self {
            Self {
                account: value.account,
                blsVK: value.bls_vk,
                schnorrVK: value.schnorr_vk,
                commission: value.commission,
                blsSig: value.bls_sig.into(),
                schnorrSig: value.schnorr_sig.clone(),
                metadataUri: "dummy-meta".to_string(),
                x25519Key: alloy::primitives::FixedBytes(value.x25519_key),
                p2pAddr: value.p2p_addr.clone(),
            }
        }
    }

    impl From<&TestValidator> for ConsensusKeysUpdated {
        fn from(value: &TestValidator) -> Self {
            Self {
                account: value.account,
                blsVK: value.bls_vk,
                schnorrVK: value.schnorr_vk,
            }
        }
    }

    impl From<&TestValidator> for ConsensusKeysUpdatedV2 {
        fn from(value: &TestValidator) -> Self {
            Self {
                account: value.account,
                blsVK: value.bls_vk,
                schnorrVK: value.schnorr_vk,
                blsSig: value.bls_sig.into(),
                schnorrSig: value.schnorr_sig.clone(),
            }
        }
    }

    impl From<&TestValidator> for ValidatorExit {
        fn from(value: &TestValidator) -> Self {
            Self {
                validator: value.account,
            }
        }
    }

    impl RegisteredValidator<BLSPubKey> {
        pub fn mock() -> RegisteredValidator<BLSPubKey> {
            let val = TestValidator::random();
            let rng = &mut rand::thread_rng();
            let mut seed = [1u8; 32];
            rng.fill_bytes(&mut seed);
            let mut validator_stake = alloy::primitives::U256::from(0);
            let mut delegators = HashMap::new();
            for _i in 0..=5000 {
                let stake: u64 = rng.gen_range(0..10000);
                delegators.insert(Address::random(), alloy::primitives::U256::from(stake));
                validator_stake += alloy::primitives::U256::from(stake);
            }

            let stake_table_key = BLSPubKey::try_from(val.bls_vk).expect("valid test BLS key");
            let state_ver_key =
                SchnorrPubKey::try_from(val.schnorr_vk).expect("valid test Schnorr key");

            RegisteredValidator {
                account: val.account,
                stake_table_key: Some(stake_table_key),
                state_ver_key: Some(state_ver_key),
                stake: validator_stake,
                commission: val.commission,
                delegators,
                authenticated: true,
                x25519_key: None,
                p2p_addr: None,
                slh_dsa_key: None,
            }
        }
    }

    impl AuthenticatedValidator<BLSPubKey> {
        pub fn mock() -> AuthenticatedValidator<BLSPubKey> {
            RegisteredValidator::mock()
                .try_into()
                .expect("mock validator is always authenticated")
        }

        pub fn mock_with_commission(commission: u16) -> AuthenticatedValidator<BLSPubKey> {
            let mut inner = RegisteredValidator::mock();
            inner.commission = commission;
            inner
                .try_into()
                .expect("mock validator is always authenticated")
        }
    }
}

#[cfg(test)]
mod corpus;

#[cfg(test)]
mod tests {
    use alloy::{
        node_bindings::Anvil,
        primitives::{Address, Bytes},
        providers::{ProviderBuilder, ext::AnvilApi},
        rpc::types::Log,
    };
    use espresso_contract_deployer::{
        Contract, Contracts, DEFAULT_EXIT_ESCROW_PERIOD_SECONDS, builder::DeployerArgsBuilder,
        network_config::light_client_genesis_from_stake_table,
    };
    use hotshot_contract_adapter::{
        sol_types::{G1PointSol, G2PointSol, LightClientMock, LightClientStateSol},
        stake_table::{StakeTableContractVersion, sign_address_bls},
    };
    use hotshot_types::{
        light_client::{CircuitField, StateKeyPair},
        signature_key::BLSKeyPair,
    };
    use pretty_assertions::assert_matches;
    use rstest::rstest;
    use versions::{
        DRB_AND_HEADER_UPGRADE_VERSION, EPOCH_REWARD_VERSION, EPOCH_VERSION, NEW_PROTOCOL_VERSION,
    };

    use super::*;
    use crate::{L1ClientOptions, v0::impls::testing::*};

    fn zero_g2() -> G2PointSol {
        G2PointSol {
            x0: U256::ZERO,
            x1: U256::ZERO,
            y0: U256::ZERO,
            y1: U256::ZERO,
        }
    }

    fn zero_g1() -> G1PointSol {
        G1PointSol {
            x: U256::ZERO,
            y: U256::ZERO,
        }
    }

    /// The finalized LC contract state is read through the stake table contract.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn lc_contract_finalized_state_reads_the_contract() -> anyhow::Result<()> {
        let anvil = Anvil::new().args(["--slots-in-an-epoch", "1"]).spawn();
        let wallet = anvil.wallet().unwrap();
        let deployer_address = wallet.default_signer().address();
        let provider = ProviderBuilder::new()
            .wallet(wallet)
            .connect_http(anvil.endpoint_url());
        let (genesis_state, genesis_stake) =
            light_client_genesis_from_stake_table(&Default::default(), 10)?;
        let mut contracts = Contracts::new();
        let args = DeployerArgsBuilder::default()
            .deployer(provider.clone())
            .rpc_url(anvil.endpoint_url())
            .mock_light_client(true)
            .genesis_lc_state(genesis_state)
            .genesis_st_state(genesis_stake)
            .blocks_per_epoch(100)
            .epoch_start_block(1)
            .multisig_pauser(deployer_address)
            .exit_escrow_period(U256::from(DEFAULT_EXIT_ESCROW_PERIOD_SECONDS))
            .token_name("Espresso".to_string())
            .token_symbol("ESP".to_string())
            .initial_token_supply(U256::from(100000u64))
            .ops_timelock_delay(U256::from(0))
            .ops_timelock_admin(deployer_address)
            .ops_timelock_proposers(vec![deployer_address])
            .ops_timelock_executors(vec![deployer_address])
            .safe_exit_timelock_delay(U256::from(10))
            .safe_exit_timelock_admin(deployer_address)
            .safe_exit_timelock_proposers(vec![deployer_address])
            .safe_exit_timelock_executors(vec![deployer_address])
            .build()?;
        args.deploy_to_stake_table_v3(&mut contracts).await?;

        let lc_contract = contracts.address(Contract::LightClientProxy).unwrap();
        let finalized = LightClientStateSol {
            viewNum: 3,
            blockHeight: 42,
            blockCommRoot: U256::from(7),
        };
        LightClientMock::new(lc_contract, &provider)
            .setFinalizedState(finalized.clone().into())
            .send()
            .await?
            .watch()
            .await?;

        let l1_client = L1ClientOptions::default().connect(vec![anvil.endpoint_url()])?;
        let fetcher = Fetcher::new(
            Arc::new(crate::mock::MockStateCatchup::default()),
            Arc::new(AsyncMutex::new(crate::v0_1::NoStorage)),
            l1_client.clone(),
            ChainConfig {
                stake_table_contract: contracts.address(Contract::StakeTableProxy),
                ..Default::default()
            },
        );
        l1_client.anvil_mine(Some(5), None).await?;

        let state = fetcher.lc_contract_finalized_state().await?;

        assert_eq!(state.height, 42);
        assert_eq!(state.block_comm_root, CircuitField::from(7u64));
        Ok(())
    }

    /// `eth_getLogs` counts both endpoints, so a chunk of `chunk_size` must span `chunk_size`
    /// blocks. The backward scan used to ask for `chunk_size + 1`, which providers rejected with
    /// "Block range 10001 exceeds the maximum of 10000 blocks per logs request", so the fallback
    /// scan for the token `Initialized` event could never succeed at the default range.
    #[test_log::test]
    fn test_block_range_chunks_never_exceed_chunk_size() {
        const MAX_RANGE: NonZeroU64 = NonZeroU64::new(10_000).unwrap();
        const INIT_BLOCK: u64 = 1_000_000;
        const LOWEST_BLOCK: u64 = INIT_BLOCK - 200_000 + 1;

        let width = |(from, to): &(u64, u64)| to - from + 1;

        let descending: Vec<_> =
            Fetcher::block_range_chunks_rev(LOWEST_BLOCK, INIT_BLOCK, MAX_RANGE).collect();

        assert_eq!(
            descending[0],
            (INIT_BLOCK - MAX_RANGE.get() + 1, INIT_BLOCK)
        );
        assert_eq!(descending.last().unwrap().0, LOWEST_BLOCK);
        for chunk in &descending {
            assert_eq!(width(chunk), MAX_RANGE.get(), "chunk {chunk:?} is missized");
        }
        for pair in descending.windows(2) {
            assert_eq!(pair[0].0, pair[1].1 + 1, "gap or overlap at {pair:?}");
        }

        let ascending: Vec<_> =
            Fetcher::block_range_chunks(LOWEST_BLOCK, INIT_BLOCK, MAX_RANGE).collect();
        for chunk in &ascending {
            assert!(
                width(chunk) <= MAX_RANGE.get(),
                "chunk {chunk:?} exceeds {MAX_RANGE}"
            );
        }

        assert_eq!(ascending[0].0, LOWEST_BLOCK);
        assert_eq!(ascending.last().unwrap().1, INIT_BLOCK);
        for pair in ascending.windows(2) {
            assert_eq!(pair[1].0, pair[0].1 + 1, "gap or overlap at {pair:?}");
        }

        // A range shorter than one chunk, and one bottoming out at genesis, must both terminate.
        assert_eq!(
            Fetcher::block_range_chunks_rev(0, 5, MAX_RANGE).collect::<Vec<_>>(),
            vec![(0, 5)]
        );
        assert_eq!(
            Fetcher::block_range_chunks_rev(0, MAX_RANGE.get(), MAX_RANGE).collect::<Vec<_>>(),
            vec![(1, MAX_RANGE.get()), (0, 0)]
        );
    }

    /// The chunks cover the range where `from_block + chunk_size` or `to_block + 1` is not a
    /// `u64`. The sum used to wrap in release builds, which ended the iterator before the range
    /// was covered, and to panic in debug builds.
    #[test_log::test]
    fn test_block_range_chunks_at_the_u64_bounds() {
        let chunks = |from, to, size| {
            let size = NonZeroU64::new(size).unwrap();
            Fetcher::block_range_chunks(from, to, size).collect::<Vec<_>>()
        };
        const MAX: u64 = u64::MAX;

        assert_eq!(chunks(2, 100, MAX), vec![(2, 100)]);
        assert_eq!(chunks(0, MAX, MAX), vec![(0, MAX - 1), (MAX, MAX)]);
        assert_eq!(
            chunks(MAX - 4, MAX, 2),
            vec![(MAX - 4, MAX - 3), (MAX - 2, MAX - 1), (MAX, MAX)]
        );
        assert_eq!(
            chunks(MAX - 5, MAX - 1, 4),
            vec![(MAX - 5, MAX - 2), (MAX - 1, MAX - 1)]
        );
        assert_eq!(chunks(MAX, MAX, 1), vec![(MAX, MAX)]);
        assert_eq!(chunks(5, 4, MAX), vec![]);
        assert_eq!(chunks(MAX, 0, 1), vec![]);
    }

    #[test_log::test]
    fn test_from_l1_events() -> anyhow::Result<()> {
        // Build a stake table with one DA node and one consensus node.
        let val_1 = TestValidator::random();
        let val_1_new_keys = val_1.randomize_keys();
        let val_2 = TestValidator::random();
        let val_2_new_keys = val_2.randomize_keys();
        let delegator = Address::random();
        let mut events: Vec<StakeTableEvent> = [
            ValidatorRegistered::from(&val_1).into(),
            ValidatorRegisteredV2::from(&val_2).into(),
            Delegated {
                delegator,
                validator: val_1.account,
                amount: U256::from(10),
            }
            .into(),
            ConsensusKeysUpdated::from(&val_1_new_keys).into(),
            ConsensusKeysUpdatedV2::from(&val_2_new_keys).into(),
            Undelegated {
                delegator,
                validator: val_1.account,
                amount: U256::from(7),
            }
            .into(),
            // delegate to the same validator again
            Delegated {
                delegator,
                validator: val_1.account,
                amount: U256::from(5),
            }
            .into(),
            // delegate to the second validator
            Delegated {
                delegator: Address::random(),
                validator: val_2.account,
                amount: U256::from(3),
            }
            .into(),
        ]
        .to_vec();

        let validators_set = ValidatorSet::from_l1_events(events.iter().cloned(), EPOCH_VERSION)?;
        let st = validators_set.active_validators;
        let st_val_1 = st.get(&val_1.account).unwrap();
        // final staked amount should be 10 (delegated) - 7 (undelegated) + 5 (Delegated)
        assert_eq!(st_val_1.stake, U256::from(8));
        assert_eq!(st_val_1.commission, val_1.commission);
        assert_eq!(st_val_1.delegators.len(), 1);
        // final delegated amount should be 10 (delegated) - 7 (undelegated) + 5 (Delegated)
        assert_eq!(*st_val_1.delegators.get(&delegator).unwrap(), U256::from(8));

        let st_val_2 = st.get(&val_2.account).unwrap();
        assert_eq!(st_val_2.stake, U256::from(3));
        assert_eq!(st_val_2.commission, val_2.commission);
        assert_eq!(st_val_2.delegators.len(), 1);

        events.push(ValidatorExit::from(&val_1).into());

        let validator_set = ValidatorSet::from_l1_events(events.iter().cloned(), EPOCH_VERSION)?;
        let st = validator_set.active_validators;
        // The first validator should have been removed
        assert_eq!(st.get(&val_1.account), None);

        // The second validator should be unchanged
        let st_val_2 = st.get(&val_2.account).unwrap();
        assert_eq!(st_val_2.stake, U256::from(3));
        assert_eq!(st_val_2.commission, val_2.commission);
        assert_eq!(st_val_2.delegators.len(), 1);

        // remove the 2nd validator
        events.push(ValidatorExit::from(&val_2).into());

        // This should fail because the validator has exited and no longer exists in the stake table.
        assert!(ValidatorSet::from_l1_events(events.iter().cloned(), EPOCH_VERSION).is_err());

        Ok(())
    }

    #[test]
    fn test_from_l1_events_failures() -> anyhow::Result<()> {
        let val = TestValidator::random();
        let delegator = Address::random();

        let register: StakeTableEvent = ValidatorRegistered::from(&val).into();
        let register_v2: StakeTableEvent = ValidatorRegisteredV2::from(&val).into();
        let delegate: StakeTableEvent = Delegated {
            delegator,
            validator: val.account,
            amount: U256::from(10),
        }
        .into();
        let key_update: StakeTableEvent = ConsensusKeysUpdated::from(&val).into();
        let key_update_v2: StakeTableEvent = ConsensusKeysUpdatedV2::from(&val).into();
        let undelegate: StakeTableEvent = Undelegated {
            delegator,
            validator: val.account,
            amount: U256::from(7),
        }
        .into();

        let exit: StakeTableEvent = ValidatorExit::from(&val).into();

        let cases = [
            vec![exit],
            vec![undelegate.clone()],
            vec![delegate.clone()],
            vec![key_update],
            vec![key_update_v2],
            vec![register.clone(), register.clone()],
            vec![register_v2.clone(), register_v2.clone()],
            vec![register.clone(), register_v2.clone()],
            vec![register_v2.clone(), register.clone()],
            vec![
                register,
                delegate.clone(),
                undelegate.clone(),
                undelegate.clone(),
            ],
            vec![register_v2, delegate, undelegate.clone(), undelegate],
        ];

        for events in cases.iter() {
            // NOTE: not selecting the active validator set because we care about wrong sequences of
            // events being detected. If we compute the active set we will also get an error if the
            // set is empty but that's not what we want to test here.
            let res = validators_from_l1_events(events.iter().cloned());
            assert!(
                res.is_err(),
                "events {res:?}, not a valid sequence of events"
            );
        }
        Ok(())
    }

    #[test]
    fn test_validators_selection() {
        let mut candidates = IndexMap::new();
        let mut highest_stake = alloy::primitives::U256::ZERO;

        for _i in 0..3000 {
            let candidate = RegisteredValidator::mock();
            candidates.insert(candidate.account, candidate.clone());

            if candidate.stake > highest_stake {
                highest_stake = candidate.stake;
            }
        }

        let minimum_stake = highest_stake / U256::from(VID_TARGET_TOTAL_STAKE);

        let selected_validators = select_active_validator_set(&candidates, EPOCH_VERSION)
            .expect("Failed to select validators");
        assert!(
            selected_validators.len() <= MAX_VALIDATORS,
            "validators len is {}, expected at most {MAX_VALIDATORS}",
            selected_validators.len()
        );

        let mut selected_validators_highest_stake = alloy::primitives::U256::ZERO;
        // Ensure every validator in the final selection is above or equal to minimum stake
        for (address, validator) in &selected_validators {
            assert!(
                validator.stake >= minimum_stake,
                "Validator {:?} has stake below minimum: {}",
                address,
                validator.stake
            );

            if validator.stake > selected_validators_highest_stake {
                selected_validators_highest_stake = validator.stake;
            }
        }
    }

    // For a bug where the GCL did not match the stake table contract implementation and allowed
    // duplicated BLS keys via the update keys events.
    #[rstest::rstest]
    fn test_regression_non_unique_bls_keys_not_discarded(
        #[values(
            StakeTableContractVersion::V1,
            StakeTableContractVersion::V2,
            StakeTableContractVersion::V3
        )]
        version: StakeTableContractVersion,
    ) {
        let val = TestValidator::random();
        let register: StakeTableEvent = match version {
            StakeTableContractVersion::V1 => ValidatorRegistered::from(&val).into(),
            StakeTableContractVersion::V2 => ValidatorRegisteredV2::from(&val).into(),
            StakeTableContractVersion::V3 => StakeTableEvent::RegisterV3((&val).into()),
            StakeTableContractVersion::V4 => unimplemented!("no V4 case yet"),
        };
        let delegate: StakeTableEvent = Delegated {
            delegator: Address::random(),
            validator: val.account,
            amount: U256::from(10),
        }
        .into();

        // first ensure that wan build a valid stake table
        assert!(
            ValidatorSet::from_l1_events(
                vec![register.clone(), delegate.clone()].into_iter(),
                EPOCH_VERSION,
            )
            .is_ok()
        );

        // add the invalid key update (re-using the same consensus keys)
        let key_update = ConsensusKeysUpdated::from(&val).into();
        let err = ValidatorSet::from_l1_events(
            vec![register, delegate, key_update].into_iter(),
            EPOCH_VERSION,
        )
        .unwrap_err();

        let bls = BLSPubKey::try_from(val.bls_vk).expect("valid test BLS key");
        assert!(matches!(err, StakeTableError::BlsKeyAlreadyUsed(addr) if addr == bls.to_string()));
    }

    // Test that the GCL does not
    // allow re-registration for the same Ethereum account.
    #[test]
    fn test_regression_reregister_eth_account() {
        let val1 = TestValidator::random();
        let val2 = val1.randomize_keys();
        let account = val1.account;

        let register1 = ValidatorRegisteredV2::from(&val1).into();
        let deregister1 = ValidatorExit::from(&val1).into();
        let register2 = ValidatorRegisteredV2::from(&val2).into();
        let events = [register1, deregister1, register2];
        let error = validators_from_l1_events(events.iter().cloned()).unwrap_err();
        assert_matches!(error, StakeTableError::ValidatorAlreadyExited(addr) if addr == account);
    }

    #[test]
    fn test_display_log() {
        let serialized = r#"{"address":"0x0000000000000000000000000000000000000069",
            "topics":["0x0000000000000000000000000000000000000000000000000000000000000069"],
            "data":"0x69",
            "blockHash":"0x0000000000000000000000000000000000000000000000000000000000000069",
            "blockNumber":"0x69","blockTimestamp":"0x69",
            "transactionHash":"0x0000000000000000000000000000000000000000000000000000000000000069",
            "transactionIndex":"0x69","logIndex":"0x70","removed":false}"#;
        let log: Log = serde_json::from_str(serialized).unwrap();
        assert_eq!(
            log.display(),
            "Log(block=105,index=112,\
             transaction_hash=0x0000000000000000000000000000000000000000000000000000000000000069)"
        )
    }

    #[rstest]
    #[case::v1(StakeTableContractVersion::V1)]
    #[case::v2(StakeTableContractVersion::V2)]
    #[case::v3(StakeTableContractVersion::V3)]
    fn test_register_validator(#[case] version: StakeTableContractVersion) {
        let mut state = StakeTableState::default();
        let validator = TestValidator::random();

        let event = match version {
            StakeTableContractVersion::V1 => StakeTableEvent::Register((&validator).into()),
            StakeTableContractVersion::V2 => StakeTableEvent::RegisterV2((&validator).into()),
            StakeTableContractVersion::V3 => StakeTableEvent::RegisterV3((&validator).into()),
            StakeTableContractVersion::V4 => unimplemented!("no V4 case yet"),
        };

        state.apply_event(event).unwrap().unwrap();

        let stored = state.validators.get(&validator.account).unwrap();
        assert_eq!(stored.account, validator.account);
    }

    #[rstest]
    #[case::v1(StakeTableContractVersion::V1)]
    #[case::v2(StakeTableContractVersion::V2)]
    #[case::v3(StakeTableContractVersion::V3)]
    fn test_validator_already_registered(#[case] version: StakeTableContractVersion) {
        let mut stake_table_state = StakeTableState::default();

        let test_validator = TestValidator::random();

        // First registration attempt using the specified contract version
        match version {
            StakeTableContractVersion::V1 => {
                stake_table_state.apply_event(StakeTableEvent::Register((&test_validator).into()))
            },
            StakeTableContractVersion::V2 => {
                stake_table_state.apply_event(StakeTableEvent::RegisterV2((&test_validator).into()))
            },
            StakeTableContractVersion::V3 => {
                stake_table_state.apply_event(StakeTableEvent::RegisterV3((&test_validator).into()))
            },
            StakeTableContractVersion::V4 => unimplemented!("no V4 case yet"),
        }
        .unwrap()
        .unwrap(); // Expect the first registration to succeed

        // attempt using V1 registration (should fail with AlreadyRegistered)
        let v1_already_registered_result = stake_table_state
            .clone()
            .apply_event(StakeTableEvent::Register((&test_validator).into()));

        pretty_assertions::assert_matches!(
           v1_already_registered_result,  Err(StakeTableError::AlreadyRegistered(account))
                if account == test_validator.account,
           "Expected AlreadyRegistered error. version ={version:?} result={v1_already_registered_result:?}",
        );

        // attempt using V2 registration (should also fail with AlreadyRegistered)
        let v2_already_registered_result = stake_table_state
            .clone()
            .apply_event(StakeTableEvent::RegisterV2((&test_validator).into()));

        pretty_assertions::assert_matches!(
            v2_already_registered_result,
            Err(StakeTableError::AlreadyRegistered(account)) if account == test_validator.account,
            "Expected AlreadyRegistered error. version ={version:?} result={v2_already_registered_result:?}",

        );

        // attempt using V3 registration with a different x25519 key (should also fail
        // with AlreadyRegistered because the validator address is already registered)
        let v3_already_registered_result =
            stake_table_state
                .clone()
                .apply_event(StakeTableEvent::RegisterV3(
                    (&test_validator
                        .clone()
                        .with_x25519_key([43u8; 32])
                        .with_p2p_addr("127.0.0.1:9001"))
                        .into(),
                ));

        pretty_assertions::assert_matches!(
            v3_already_registered_result,
            Err(StakeTableError::AlreadyRegistered(account)) if account == test_validator.account,
            "Expected AlreadyRegistered error. version ={version:?} result={v3_already_registered_result:?}",
        );
    }

    #[test]
    fn test_register_validator_v2_auth_fails_marks_as_unauthenticated() {
        let mut state = StakeTableState::default();
        let mut val = TestValidator::random();
        val.bls_sig = Default::default();
        let event = StakeTableEvent::RegisterV2((&val).into());

        let result = state.apply_event(event);
        assert!(
            result.is_ok(),
            "Validator with invalid auth should still be accepted"
        );

        let validator = state
            .validators()
            .get(&val.account)
            .expect("validator should exist");
        assert!(
            !validator.authenticated,
            "Validator should be marked as not authenticated"
        );

        let event = StakeTableEvent::Delegate(Delegated {
            delegator: Address::random(),
            validator: val.account,
            amount: U256::from(100),
        });
        state.apply_event(event).unwrap().unwrap();

        let active = select_active_validator_set(state.validators(), EPOCH_VERSION);
        match active {
            Err(_) => {}, // No validators is valid - means the unauthenticated one was filtered
            Ok(map) => {
                assert!(
                    map.get(&val.account).is_none(),
                    "Unauthenticated validator should not be in active set"
                );
            },
        }
    }

    #[test]
    fn test_register_v2_bad_sig_preserves_parsed_bls_key() {
        let val = TestValidator::random();
        let other = TestValidator::random();
        let bad_val = TestValidator {
            bls_sig: other.bls_sig,
            ..val.clone()
        };

        let mut state = StakeTableState::default();
        state
            .apply_event(StakeTableEvent::RegisterV2((&bad_val).into()))
            .expect("no fatal error")
            .expect("registered unauthenticated");

        let registered = state.validators().get(&val.account).expect("present");
        assert!(!registered.authenticated);
        let expected_bls = BLSPubKey::try_from(val.bls_vk).expect("valid bls key");
        assert_eq!(registered.stake_table_key.as_ref(), Some(&expected_bls));
    }

    #[test]
    fn test_register_v3_bad_sig_preserves_parsed_bls_key() {
        let val = TestValidator::random();
        let other = TestValidator::random();
        let bad_val = TestValidator {
            bls_sig: other.bls_sig,
            ..val.clone()
        };

        let mut state = StakeTableState::default();
        state
            .apply_event(StakeTableEvent::RegisterV3((&bad_val).into()))
            .expect("no fatal error")
            .expect("registered unauthenticated");

        let registered = state.validators().get(&val.account).expect("present");
        assert!(!registered.authenticated);
        let expected_bls = BLSPubKey::try_from(val.bls_vk).expect("valid bls key");
        assert_eq!(registered.stake_table_key.as_ref(), Some(&expected_bls));
    }

    #[test]
    fn test_authenticated_validator_deserialize_rejects_unauthenticated() {
        let mut validator = RegisteredValidator::<BLSPubKey>::mock();
        validator.authenticated = false;

        let json = serde_json::to_string(&validator).unwrap();
        let result: Result<AuthenticatedValidator<BLSPubKey>, _> = serde_json::from_str(&json);

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("cannot deserialize unauthenticated validator"),
            "unexpected error: {err}"
        );
    }

    #[rstest]
    #[case::v1(StakeTableContractVersion::V1)]
    #[case::v2(StakeTableContractVersion::V2)]
    #[case::v3(StakeTableContractVersion::V3)]
    fn test_deregister_validator(#[case] version: StakeTableContractVersion) {
        let mut state = StakeTableState::default();
        let val = TestValidator::random();

        let reg = StakeTableEvent::Register((&val).into());
        state.apply_event(reg).unwrap().unwrap();

        let dereg = match version {
            StakeTableContractVersion::V1 => StakeTableEvent::Deregister((&val).into()),
            StakeTableContractVersion::V2 | StakeTableContractVersion::V3 => {
                StakeTableEvent::DeregisterV2(ValidatorExitV2 {
                    validator: val.account,
                    unlocksAt: U256::from(1000u64),
                })
            },
            StakeTableContractVersion::V4 => unimplemented!("no V4 case yet"),
        };
        state.apply_event(dereg).unwrap().unwrap();
        assert!(!state.validators.contains_key(&val.account));
    }

    #[rstest]
    #[case::v1(StakeTableContractVersion::V1)]
    #[case::v2(StakeTableContractVersion::V2)]
    #[case::v3(StakeTableContractVersion::V3)]
    fn test_delegate_and_undelegate(#[case] version: StakeTableContractVersion) {
        let mut state = StakeTableState::default();
        let val = TestValidator::random();
        state
            .apply_event(StakeTableEvent::Register((&val).into()))
            .unwrap()
            .unwrap();

        let delegator = Address::random();
        let amount = U256::from(1000);
        let delegate_event = StakeTableEvent::Delegate(Delegated {
            delegator,
            validator: val.account,
            amount,
        });
        state.apply_event(delegate_event).unwrap().unwrap();

        let validator = state.validators.get(&val.account).unwrap();
        assert_eq!(validator.delegators.get(&delegator).cloned(), Some(amount));

        let undelegate_event = match version {
            StakeTableContractVersion::V1 => StakeTableEvent::Undelegate(Undelegated {
                delegator,
                validator: val.account,
                amount,
            }),
            StakeTableContractVersion::V2 | StakeTableContractVersion::V3 => {
                StakeTableEvent::UndelegateV2(UndelegatedV2 {
                    delegator,
                    validator: val.account,
                    amount,
                    unlocksAt: U256::from(2000u64),
                    undelegationId: 1,
                })
            },
            StakeTableContractVersion::V4 => unimplemented!("no V4 case yet"),
        };
        state.apply_event(undelegate_event).unwrap().unwrap();
        let validator = state.validators.get(&val.account).unwrap();
        assert!(!validator.delegators.contains_key(&delegator));
    }

    #[rstest]
    #[case::v1(StakeTableContractVersion::V1)]
    #[case::v2(StakeTableContractVersion::V2)]
    #[case::v3(StakeTableContractVersion::V3)]
    fn test_key_update_event(#[case] version: StakeTableContractVersion) {
        let mut state = StakeTableState::default();
        let val = TestValidator::random();

        // Always register first using V1 to simulate upgrade scenarios
        state
            .apply_event(StakeTableEvent::Register((&val).into()))
            .unwrap()
            .unwrap();

        let new_keys = val.randomize_keys();

        let event = match version {
            StakeTableContractVersion::V1 => StakeTableEvent::KeyUpdate((&new_keys).into()),
            StakeTableContractVersion::V2 | StakeTableContractVersion::V3 => {
                StakeTableEvent::KeyUpdateV2((&new_keys).into())
            },
            StakeTableContractVersion::V4 => unimplemented!("no V4 case yet"),
        };

        state.apply_event(event).unwrap().unwrap();

        let updated = state.validators.get(&val.account).unwrap();
        let expected_bls = BLSPubKey::try_from(new_keys.bls_vk).expect("valid test BLS key");
        assert_eq!(updated.stake_table_key.as_ref(), Some(&expected_bls));
        let expected_schnorr =
            SchnorrPubKey::try_from(new_keys.schnorr_vk).expect("valid test Schnorr key");
        assert_eq!(updated.state_ver_key.as_ref(), Some(&expected_schnorr));
    }

    #[test]
    fn test_duplicate_bls_key() {
        let mut state = StakeTableState::default();
        let val = TestValidator::random();
        let event1 = StakeTableEvent::Register((&val).into());
        let mut val2 = TestValidator::random();
        val2.bls_vk = val.bls_vk;
        val2.account = Address::random();

        let event2 = StakeTableEvent::Register((&val2).into());
        state.apply_event(event1).unwrap().unwrap();
        let result = state.apply_event(event2);

        let expected_bls_key = BLSPubKey::try_from(val.bls_vk)
            .expect("valid test BLS key")
            .to_string();

        assert_matches!(
            result,
            Err(StakeTableError::BlsKeyAlreadyUsed(key))
                if key == expected_bls_key,
            "Expected BlsKeyAlreadyUsed({expected_bls_key}), but got: {result:?}",
        );
    }

    #[test]
    fn test_duplicate_schnorr_key() {
        let mut state = StakeTableState::default();
        let val = TestValidator::random();
        let event1 = StakeTableEvent::Register((&val).into());
        let mut val2 = TestValidator::random();
        val2.schnorr_vk = val.schnorr_vk;
        val2.account = Address::random();
        val2.bls_vk = val2.randomize_keys().bls_vk;

        let event2 = StakeTableEvent::Register((&val2).into());
        state.apply_event(event1).unwrap().unwrap();
        let result = state.apply_event(event2);

        let schnorr = SchnorrPubKey::try_from(val.schnorr_vk).expect("valid test Schnorr key");
        assert_matches!(
            result,
            Ok(Err(ExpectedStakeTableError::SchnorrKeyAlreadyUsed(key)))
                if key == schnorr.to_string(),
            "Expected SchnorrKeyAlreadyUsed({schnorr}), but got: {result:?}",

        );
    }

    #[test]
    fn test_duplicate_schnorr_key_v2_during_update() {
        let mut state = StakeTableState::default();

        let val1 = TestValidator::random();

        let mut rng = &mut rand::thread_rng();
        let bls_key_pair = BLSKeyPair::generate(&mut rng);

        let val2 = TestValidator {
            bls_vk: bls_key_pair.ver_key().to_affine().into(),
            bls_sig: sign_address_bls(&bls_key_pair, val1.account).into(),
            ..val1.clone()
        };
        let event1 = StakeTableEvent::RegisterV2((&val1).into());
        let event2 = StakeTableEvent::KeyUpdateV2((&val2).into());

        state.apply_event(event1).unwrap().unwrap();
        let result = state.apply_event(event2);

        let schnorr = SchnorrPubKey::try_from(val1.schnorr_vk).expect("valid test Schnorr key");
        assert_matches!(
            result,
            Ok(Err(ExpectedStakeTableError::SchnorrKeyAlreadyUsed(key)))
                if key == schnorr.to_string(),
            "Expected SchnorrKeyAlreadyUsed({schnorr}), but got: {result:?}",
        );
    }

    #[test]
    fn test_register_and_deregister_validator() {
        let mut state = StakeTableState::default();
        let validator = TestValidator::random();
        let event = StakeTableEvent::Register((&validator).into());
        state.apply_event(event).unwrap().unwrap();

        let deregister_event = StakeTableEvent::Deregister((&validator).into());
        assert!(state.apply_event(deregister_event).unwrap().is_ok());
    }

    #[test]
    fn test_commission_validation_exceeds_basis_points() {
        // Create a simple stake table with one validator
        let validator = TestValidator::random();
        let mut stake_table = StakeTableState::default();

        // Register the validator first
        let registration_event = ValidatorRegistered::from(&validator).into();
        stake_table
            .apply_event(registration_event)
            .unwrap()
            .unwrap();

        // Test that a commission exactly at the limit is allowed
        let valid_commission_event = CommissionUpdated {
            validator: validator.account,
            timestamp: Default::default(),
            oldCommission: 0,
            newCommission: COMMISSION_BASIS_POINTS, // Exactly at the limit
        }
        .into();
        stake_table
            .apply_event(valid_commission_event)
            .unwrap()
            .unwrap();

        let invalid_commission = COMMISSION_BASIS_POINTS + 1;
        let invalid_commission_event = CommissionUpdated {
            validator: validator.account,
            timestamp: Default::default(),
            oldCommission: 0,
            newCommission: invalid_commission,
        }
        .into();

        let err = stake_table
            .apply_event(invalid_commission_event)
            .unwrap_err();

        assert_matches!(
            err,
            StakeTableError::InvalidCommission(addr, invalid_commission)
                if addr == addr && invalid_commission == invalid_commission);
    }

    /// A delegation that takes a validator's stake beyond 256 bits is an error and leaves
    /// the state as it was. A light client replays events a server sends, so they can
    /// hold such a delegation.
    #[test]
    fn test_delegate_overflow_is_rejected() {
        let mut state = StakeTableState::default();
        let validator = TestValidator::random();
        let account = validator.account;
        state
            .apply_event(StakeTableEvent::Register((&validator).into()))
            .unwrap()
            .unwrap();
        let delegator = Address::random();
        let delegate = |delegator, amount| {
            StakeTableEvent::Delegate(Delegated {
                delegator,
                validator: account,
                amount,
            })
        };
        state
            .apply_event(delegate(delegator, U256::MAX))
            .unwrap()
            .unwrap();
        let before = state.clone();

        for delegator in [delegator, Address::random()] {
            assert_matches!(
                state.apply_event(delegate(delegator, U256::from(1))),
                Err(StakeTableError::StakeOverflow(addr)) if addr == account
            );
            assert_eq!(state, before);
        }
    }

    /// A delegation that takes a delegator's amount beyond 256 bits is an error and leaves
    /// the state as it was, also where the validator's stake has room for it.
    ///
    /// Replaying events keeps the stake equal to the sum of the delegations, so this
    /// takes a state built another way, as one decoded from storage can be.
    #[test]
    fn test_delegate_overflow_of_delegator_is_rejected() {
        let mut state = StakeTableState::default();
        let validator = TestValidator::random();
        let account = validator.account;
        state
            .apply_event(StakeTableEvent::Register((&validator).into()))
            .unwrap()
            .unwrap();
        let delegator = Address::random();
        state
            .validators
            .get_mut(&account)
            .unwrap()
            .delegators
            .insert(delegator, U256::MAX);
        let before = state.clone();

        assert_matches!(
            state.apply_event(StakeTableEvent::Delegate(Delegated {
                delegator,
                validator: account,
                amount: U256::from(1),
            })),
            Err(StakeTableError::StakeOverflow(addr)) if addr == account
        );
        assert_eq!(state, before);
    }

    #[test]
    fn test_delegate_zero_amount_is_rejected() {
        let mut state = StakeTableState::default();
        let validator = TestValidator::random();
        let account = validator.account;
        state
            .apply_event(StakeTableEvent::Register((&validator).into()))
            .unwrap()
            .unwrap();

        let delegator = Address::random();
        let amount = U256::ZERO;
        let event = StakeTableEvent::Delegate(Delegated {
            delegator,
            validator: account,
            amount,
        });
        let result = state.apply_event(event);

        assert_matches!(
            result,
            Err(StakeTableError::ZeroDelegatorStake(addr))
                if addr == delegator,
            "delegator stake is zero"

        );
    }

    #[test]
    fn test_undelegate_more_than_stake_fails() {
        let mut state = StakeTableState::default();
        let validator = TestValidator::random();
        let account = validator.account;
        state
            .apply_event(StakeTableEvent::Register((&validator).into()))
            .unwrap()
            .unwrap();

        let delegator = Address::random();
        let event = StakeTableEvent::Delegate(Delegated {
            delegator,
            validator: account,
            amount: U256::from(10u64),
        });
        state.apply_event(event).unwrap().unwrap();

        let result = state.apply_event(StakeTableEvent::Undelegate(Undelegated {
            delegator,
            validator: account,
            amount: U256::from(20u64),
        }));
        assert_matches!(
            result,
            Err(StakeTableError::InsufficientStake),
            "Expected InsufficientStake error, got: {result:?}",
        );
    }

    #[test]
    fn test_apply_event_does_not_modify_state_on_error() {
        let mut state = StakeTableState::default();
        let validator = TestValidator::random();
        let delegator = Address::random();

        state
            .apply_event(StakeTableEvent::Register((&validator).into()))
            .unwrap()
            .unwrap();

        // AlreadyRegistered error
        let state_before = state.clone();
        let result = state.apply_event(StakeTableEvent::Register((&validator).into()));
        assert_matches!(result, Err(StakeTableError::AlreadyRegistered(_)));
        assert_eq!(
            state, state_before,
            "State should not change on AlreadyRegistered error"
        );

        // Duplicate BLS key error
        let state_before = state.clone();
        let mut validator2 = TestValidator::random();
        validator2.bls_vk = validator.bls_vk; // Reuse BLS key
        let result = state.apply_event(StakeTableEvent::Register((&validator2).into()));
        assert_matches!(result, Err(StakeTableError::BlsKeyAlreadyUsed(_)));
        assert_eq!(
            state, state_before,
            "State should not change on BlsKeyAlreadyUsed error"
        );

        // ValidatorNotFound error on deregister
        let state_before = state.clone();
        let nonexistent_validator = TestValidator::random();
        let result =
            state.apply_event(StakeTableEvent::Deregister((&nonexistent_validator).into()));
        assert_matches!(result, Err(StakeTableError::ValidatorNotFound(_)));
        assert_eq!(
            state, state_before,
            "State should not change on ValidatorNotFound error"
        );

        // ValidatorNotFound error on undelegate
        let state_before = state.clone();
        let result = state.apply_event(StakeTableEvent::Undelegate(Undelegated {
            delegator: Address::random(),
            validator: Address::random(),
            amount: U256::from(100u64),
        }));
        assert_matches!(result, Err(StakeTableError::ValidatorNotFound(_)));
        assert_eq!(
            state, state_before,
            "State should not change on ValidatorNotFound error for Undelegate"
        );

        state
            .apply_event(StakeTableEvent::Delegate(Delegated {
                delegator,
                validator: validator.account,
                amount: U256::from(100u64),
            }))
            .unwrap()
            .unwrap();

        // DelegatorNotFound error on undelegate
        let state_before = state.clone();
        let non_existent_delegator = Address::random();
        let result = state.apply_event(StakeTableEvent::Undelegate(Undelegated {
            delegator: non_existent_delegator,
            validator: validator.account,
            amount: U256::from(50u64),
        }));
        assert_matches!(result, Err(StakeTableError::DelegatorNotFound(_)));
        assert_eq!(
            state, state_before,
            "State should not change on DelegatorNotFound error"
        );

        // InsufficientStake error on undelegate
        let state_before = state.clone();
        let result = state.apply_event(StakeTableEvent::Undelegate(Undelegated {
            delegator,
            validator: validator.account,
            amount: U256::from(200u64),
        }));
        assert_matches!(result, Err(StakeTableError::InsufficientStake));
        assert_eq!(
            state, state_before,
            "State should not change on InsufficientStake error"
        );

        // InsufficientStake when validator total stake would be less than amount
        let validator2 = TestValidator::random();
        let delegator2 = Address::random();

        state
            .apply_event(StakeTableEvent::Register((&validator2).into()))
            .unwrap()
            .unwrap();

        state
            .apply_event(StakeTableEvent::Delegate(Delegated {
                delegator: delegator2,
                validator: validator2.account,
                amount: U256::from(50u64),
            }))
            .unwrap()
            .unwrap();
        let state_before = state.clone();
        let result = state.apply_event(StakeTableEvent::Undelegate(Undelegated {
            delegator: delegator2,
            validator: validator2.account,
            amount: U256::from(100u64),
        }));
        assert_matches!(result, Err(StakeTableError::InsufficientStake));
        assert_eq!(state, state_before,);

        // ZeroDelegatorStake error
        let state_before = state.clone();
        let result = state.apply_event(StakeTableEvent::Delegate(Delegated {
            delegator: Address::random(),
            validator: validator.account,
            amount: U256::ZERO,
        }));
        assert_matches!(result, Err(StakeTableError::ZeroDelegatorStake(_)));
        assert_eq!(
            state, state_before,
            "State should not change on ZeroDelegatorStake error"
        );
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_decaf_stake_table() {
        // The following commented-out block demonstrates how the `decaf_stake_table_events.json`
        // and `decaf_stake_table.json` files were originally generated.

        // It generates decaf stake table data by fetching events from the contract,
        // writes events and the constructed stake table to JSON files.

        /*
        let l1 = L1Client::new(vec!["https://ethereum-sepolia.publicnode.com"
            .parse()
            .unwrap()])
        .unwrap();
        let contract_address = "0x40304fbe94d5e7d1492dd90c53a2d63e8506a037";

        let events = Fetcher::fetch_events_from_contract(
            l1,
            contract_address.parse().unwrap(),
            None,
            8582328,
        )
        .await?;

        // Serialize and write sorted events
        let json_events = serde_json::to_string_pretty(&sorted_events)?;
        let mut events_file = File::create("decaf_stake_table_events.json").await?;
        events_file.write_all(json_events.as_bytes()).await?;

        // Process into stake table
        let stake_table = validators_from_l1_events(sorted_events.into_iter().map(|(_, e)| e))?;

        // Serialize and write stake table
        let json_stake_table = serde_json::to_string_pretty(&stake_table)?;
        let mut stake_file = File::create("decaf_stake_table.json").await?;
        stake_file.write_all(json_stake_table.as_bytes()).await?;
        */

        let events_json =
            std::fs::read_to_string("../../../data/v3/decaf_stake_table_events.json").unwrap();
        let events: Vec<(EventKey, StakeTableEvent)> = serde_json::from_str(&events_json).unwrap();

        // Reconstruct stake table from events
        let reconstructed_stake_table =
            ValidatorSet::from_l1_events(events.into_iter().map(|(_, e)| e), EPOCH_VERSION)
                .unwrap()
                .active_validators;

        let stake_table_json =
            std::fs::read_to_string("../../../data/v3/decaf_stake_table.json").unwrap();
        let expected: AuthenticatedValidatorMap = serde_json::from_str(&stake_table_json).unwrap();

        assert_eq!(
            reconstructed_stake_table, expected,
            "Stake table reconstructed from events does not match the expected stake table "
        );
    }

    async fn snapshot_stake_table_commit(
        network: &str,
        rpc_url: &str,
        contract: &str,
        to_block: u64,
    ) {
        let l1 = L1ClientOptions {
            l1_events_max_retry_duration: Duration::from_secs(120),
            l1_events_max_block_range: NonZeroU64::new(10_000).unwrap(),
            l1_retry_delay: Duration::from_secs(2),
            ..Default::default()
        }
        .connect(vec![rpc_url.parse().unwrap()])
        .expect("unable to construct l1 client");

        let events =
            Fetcher::fetch_events_from_contract(l1, contract.parse().unwrap(), None, to_block)
                .await
                .unwrap();

        let validator_set =
            ValidatorSet::from_l1_events(events.into_iter().map(|(_, e)| e), EPOCH_VERSION)
                .expect("failed to build validator set");

        let active_as_registered = to_registered_validator_map(validator_set.active_validators());
        let active_state = StakeTableState::new(
            active_as_registered,
            Default::default(),
            Default::default(),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let active_commit = active_state.commit();

        let summary = format!(
            "network: {network}\nto_block: {to_block}\nstake_table_contract: \
             {contract}\nstake_table_hash: {}\nactive_validators_commit: {}\nall_validators: \
             {}\nactive_validators: {}\n",
            validator_set
                .stake_table_hash()
                .expect("stake_table_hash should be set"),
            active_commit,
            validator_set.all_validators().len(),
            validator_set.active_validators().len(),
        );

        let mut settings = insta::Settings::clone_current();
        let data_dir = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap())
            .join("../../../data/insta_snapshots");
        settings.set_snapshot_path(data_dir);
        settings.set_prepend_module_to_snapshot(false);
        settings.bind(|| {
            insta::assert_snapshot!(format!("{network}_stake_table_snapshot"), summary);
        });
    }

    #[ignore = "talks to public Sepolia RPC"]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn snapshot_decaf_stake_table_commit() {
        snapshot_stake_table_commit(
            "decaf",
            "https://ethereum-sepolia.publicnode.com",
            "0x40304fbe94d5e7d1492dd90c53a2d63e8506a037",
            10_935_000,
        )
        .await;
    }

    #[ignore = "talks to public Ethereum mainnet RPC"]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn snapshot_mainnet_stake_table_commit() {
        snapshot_stake_table_commit(
            "mainnet",
            "https://ethereum-rpc.publicnode.com",
            "0xcef474d372b5b09defe2af187bf17338dc704451",
            25_188_000,
        )
        .await;
    }

    /// Fetches the initial supply from L1 for `stake_table_contract` and asserts it matches the
    /// constant hardcoded in `known_initial_supply`.
    ///
    /// Guards against a wrong hardcoded constant: since `known_initial_supply` is consulted
    /// before any L1 call, a wrong value would make this node compute different block rewards
    /// from the rest of the network, a consensus fault.
    async fn assert_known_initial_supply_matches_l1(
        rpc_url: &str,
        chain_id: ChainId,
        stake_table_contract: Address,
    ) {
        let expected = known_initial_supply(chain_id, stake_table_contract)
            .expect("stake table contract must have a hardcoded initial supply");

        let l1 = L1ClientOptions {
            l1_events_max_retry_duration: Duration::from_secs(120),
            l1_events_max_block_range: NonZeroU64::new(10_000).unwrap(),
            l1_retry_delay: Duration::from_secs(2),
            ..Default::default()
        }
        .connect(vec![rpc_url.parse().unwrap()])
        .expect("unable to construct l1 client");

        let fetcher = Fetcher::new(
            Arc::new(crate::mock::MockStateCatchup::default()),
            Arc::new(AsyncMutex::new(crate::v0_1::NoStorage)),
            l1,
            ChainConfig {
                chain_id,
                stake_table_contract: Some(stake_table_contract),
                ..Default::default()
            },
        );

        let fetched = fetcher
            .fetch_and_update_initial_supply()
            .await
            .expect("failed to fetch initial supply from L1");

        assert_eq!(
            fetched, expected,
            "hardcoded initial supply for {stake_table_contract} does not match L1"
        );
    }

    /// Needs an archival RPC: publicnode's free tier rejects the full-range `eth_getLogs` with
    /// "Archive requests require a personal token". Tenderly's public gateway serves it.
    ///
    /// Tenderly rejects `finalized` as a `toBlock`, so the full-range query fails there and
    /// `scan_token_contract_initialized_event_log` finds the event instead, in one chunk.
    #[ignore = "talks to public Ethereum mainnet RPC"]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn fetch_initial_supply_matches_mainnet_constant() {
        assert_known_initial_supply_matches_l1(
            "https://mainnet.gateway.tenderly.co",
            MAINNET_CHAIN_ID,
            MAINNET_STAKE_TABLE_CONTRACT,
        )
        .await;
    }

    /// Needs an archival RPC with working topic-indexed log queries. Confirmed by hand that
    /// publicnode's free-tier Sepolia endpoint is not one: a topic-filtered `eth_getLogs`
    /// silently returns no results for this block range, even though an unfiltered query over
    /// the same range and address returns the `Initialized` log. That makes
    /// `EspToken::Initialized_filter` unusable there, and the scan fallback exhausts
    /// `MAX_BLOCKS_SCANNED` without ever seeing the event.
    #[ignore = "talks to public Sepolia RPC"]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn fetch_initial_supply_matches_decaf_constant() {
        assert_known_initial_supply_matches_l1(
            "https://sepolia.gateway.tenderly.co",
            DECAF_CHAIN_ID,
            DECAF_STAKE_TABLE_CONTRACT,
        )
        .await;
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    #[should_panic]
    async fn test_large_max_events_range_panic() {
        // decaf stake table contract address
        let contract_address = "0x40304fbe94d5e7d1492dd90c53a2d63e8506a037";

        let l1 = L1ClientOptions {
            l1_events_max_retry_duration: Duration::from_secs(30),
            // max block range for public node rpc is 50000 so this should result in a panic
            l1_events_max_block_range: NonZeroU64::new(10_u64.pow(9)).unwrap(),
            l1_retry_delay: Duration::from_secs(1),
            ..Default::default()
        }
        .connect(vec![
            "https://ethereum-sepolia.publicnode.com".parse().unwrap(),
        ])
        .expect("unable to construct l1 client");

        let latest_block = l1.provider.get_block_number().await.unwrap();
        let _events = Fetcher::fetch_events_from_contract(
            l1,
            contract_address.parse().unwrap(),
            None,
            latest_block,
        )
        .await
        .unwrap();
    }

    /// Pins the block reward each hardcoded initial supply produces.
    ///
    /// `known_initial_supply` has no local symptom when wrong: the node keeps computing
    /// rewards, just different ones from the rest of the network. The live-chain tests above
    /// need an archival RPC and do not run in CI, so a digit slip has to fail here.
    #[test]
    fn block_reward_for_known_initial_supplies() {
        let reward = |supply: U256| {
            ((supply * U256::from(INFLATION_RATE)) / U256::from(BLOCKS_PER_YEAR))
                .checked_div(U256::from(COMMISSION_BASIS_POINTS))
                .unwrap()
        };

        assert_eq!(
            reward(U256::from(MAINNET_INITIAL_SUPPLY_WEI)),
            U256::from(6_830_289_193_302_891_933u128)
        );
        assert_eq!(
            reward(U256::from(DECAF_INITIAL_SUPPLY_WEI)),
            U256::from(19_025_875_190_258_751_902u128)
        );
    }

    /// Pins the constants themselves, so a digit slip fails here as well as in the reward test.
    #[test]
    fn known_initial_supply_values() {
        assert_eq!(
            known_initial_supply(MAINNET_CHAIN_ID, MAINNET_STAKE_TABLE_CONTRACT),
            Some(U256::from_str("3590000000000000000000000000").unwrap())
        );
        assert_eq!(
            known_initial_supply(DECAF_CHAIN_ID, DECAF_STAKE_TABLE_CONTRACT),
            Some(U256::from_str("10000000000000000000000000000").unwrap())
        );
        assert_eq!(
            known_initial_supply(MAINNET_CHAIN_ID, Address::repeat_byte(9)),
            None
        );
        assert_eq!(
            known_initial_supply(DECAF_CHAIN_ID, MAINNET_STAKE_TABLE_CONTRACT),
            None
        );
        assert_eq!(
            known_initial_supply(ChainId(U256::from(9)), MAINNET_STAKE_TABLE_CONTRACT),
            None
        );
    }

    /// The hardcoded chain ids and addresses are the ones the networks actually run, per their
    /// genesis files.
    #[test]
    fn known_chains_match_genesis() {
        let genesis = |network: &str| {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../data/genesis")
                .join(format!("{network}.toml"));
            let genesis: toml::Value =
                toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            let chain_config = &genesis["chain_config"];
            (
                ChainId(U256::from(chain_config["chain_id"].as_integer().unwrap())),
                chain_config["stake_table_contract"]
                    .as_str()
                    .unwrap()
                    .parse::<Address>()
                    .unwrap(),
            )
        };

        assert_eq!(
            genesis("mainnet"),
            (MAINNET_CHAIN_ID, MAINNET_STAKE_TABLE_CONTRACT)
        );
        assert_eq!(
            genesis("decaf"),
            (DECAF_CHAIN_ID, DECAF_STAKE_TABLE_CONTRACT)
        );
    }

    /// `initial_supply_or_fetch` short-circuits on a known chain without touching the L1.
    /// `Fetcher::mock` points at an unroutable L1, so the fetch path would hang; the timeout
    /// turns that regression into a named failure instead of a CI job timeout.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn initial_supply_or_fetch_skips_l1_for_known_chains() {
        for (chain_id, contract, expected) in [
            (
                MAINNET_CHAIN_ID,
                MAINNET_STAKE_TABLE_CONTRACT,
                MAINNET_INITIAL_SUPPLY_WEI,
            ),
            (
                DECAF_CHAIN_ID,
                DECAF_STAKE_TABLE_CONTRACT,
                DECAF_INITIAL_SUPPLY_WEI,
            ),
        ] {
            let fetcher = Fetcher::mock();
            {
                let mut chain_config = fetcher.chain_config.lock().await;
                chain_config.chain_id = chain_id;
                chain_config.stake_table_contract = Some(contract);
            }

            let supply =
                tokio::time::timeout(Duration::from_secs(5), fetcher.initial_supply_or_fetch())
                    .await
                    .expect(
                        "initial_supply_or_fetch reached the L1 fetch path for a known contract",
                    )
                    .unwrap();

            assert_eq!(supply, U256::from(expected));
        }
    }

    #[test]
    fn sanity_check_p_and_rp() {
        let total_stake = BigDecimal::from_str("1000").unwrap();
        let total_supply = BigDecimal::from_str("10000").unwrap(); // p = 0.1

        let (p, rp) =
            calculate_proportion_staked_and_reward_rate(&total_stake, &total_supply).unwrap();

        assert!(p > BigDecimal::zero());
        assert!(p < BigDecimal::one());
        assert!(rp > BigDecimal::zero());
    }

    #[test]
    fn test_p_out_of_range() {
        let total_stake = BigDecimal::from_str("1000").unwrap();
        let total_supply = BigDecimal::from_str("500").unwrap(); // p = 2.0

        let result = calculate_proportion_staked_and_reward_rate(&total_stake, &total_supply);
        assert!(result.is_err());
    }

    #[test]
    fn test_zero_total_supply() {
        let total_stake = BigDecimal::from_str("1000").unwrap();
        let total_supply = BigDecimal::from(0);

        let result = calculate_proportion_staked_and_reward_rate(&total_stake, &total_supply);
        assert!(result.is_err());
    }

    #[test]
    fn test_valid_p_and_rp() {
        let total_stake = BigDecimal::from_str("5000").unwrap();
        let total_supply = BigDecimal::from_str("10000").unwrap();

        let (p, rp) =
            calculate_proportion_staked_and_reward_rate(&total_stake, &total_supply).unwrap();

        assert_eq!(p, BigDecimal::from_str("0.5").unwrap());
        assert!(rp > BigDecimal::from_str("0.0").unwrap());
    }

    #[test]
    fn test_very_small_p() {
        let total_stake = BigDecimal::from_str("1").unwrap(); // 1 wei
        let total_supply = BigDecimal::from_str("10000000000000000000000000000").unwrap(); // 10B * 1e18

        let (p, rp) =
            calculate_proportion_staked_and_reward_rate(&total_stake, &total_supply).unwrap();

        assert!(p > BigDecimal::from_str("0").unwrap());
        assert!(p < BigDecimal::from_str("1e-18").unwrap()); // p should be extremely small
        assert!(rp > BigDecimal::zero());
    }

    #[test]
    fn test_p_very_close_to_one() {
        let total_stake = BigDecimal::from_str("9999999999999999999999999999").unwrap();
        let total_supply = BigDecimal::from_str("10000000000000000000000000000").unwrap();

        let (p, rp) =
            calculate_proportion_staked_and_reward_rate(&total_stake, &total_supply).unwrap();

        assert!(p < BigDecimal::one());
        assert!(p > BigDecimal::from_str("0.999999999999999999999999999").unwrap());
        assert!(rp > BigDecimal::zero());
    }

    /// tests `calculate_proportion_staked_and_reward_rate` produces correct p and R(p) values
    /// across a range of stake proportions within a small numerical tolerance.
    ///
    #[test]
    fn test_reward_rate_rp() {
        let test_cases = [
            // p , R(p)
            ("0.0000", "0.2121"), // 0%
            ("0.0050", "0.2121"), // 0.5%
            ("0.0100", "0.2121"), // 1%
            ("0.0250", "0.1342"), // 2.5%
            ("0.0500", "0.0949"), // 5%
            ("0.1000", "0.0671"), // 10%
            ("0.2500", "0.0424"), // 25%
            ("0.5000", "0.0300"), // 50%
            ("0.7500", "0.0245"), // 75%
            ("1.0000", "0.0212"), // 100%
        ];

        let tolerance = BigDecimal::from_str("0.0001").unwrap();

        let total_supply = BigDecimal::from_u32(10_000).unwrap();

        for (p, rp) in test_cases {
            let p = BigDecimal::from_str(p).unwrap();
            let expected_rp = BigDecimal::from_str(rp).unwrap();

            let total_stake = &p * &total_supply;

            let (computed_p, computed_rp) =
                calculate_proportion_staked_and_reward_rate(&total_stake, &total_supply).unwrap();

            assert!(
                (&computed_p - &p).abs() < tolerance,
                "p mismatch: got {computed_p}, expected {p}"
            );

            assert!(
                (&computed_rp - &expected_rp).abs() < tolerance,
                "R(p) mismatch for p={p}: got {computed_rp}, expected {expected_rp}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_dynamic_block_reward_with_expected_values() {
        // 10B tokens = 10_000_000_000 * 10^18
        let total_supply = U256::from_str("10000000000000000000000000000").unwrap();
        let total_supply_bd = BigDecimal::from_str(&total_supply.to_string()).unwrap();

        let test_cases = [
            // --- Block time: 1 ms ---
            ("0.0000", "0.2121", 1, "0"), // 0% staked → inflation = 0 → 0 tokens
            ("0.0050", "0.2121", 1, "3362823439878234"), // 0.105% inflation → ~0.00336 tokens
            ("0.0100", "0.2121", 1, "6725646879756468"), // 0.2121% inflation → ~0.00673 tokens
            ("0.0250", "0.1342", 1, "10638635210553018"), // 0.3355% inflation → ~0.01064 tokens
            ("0.0500", "0.0949", 1, "15046296296296296"), // 0.4745% inflation → ~0.01505 tokens
            ("0.1000", "0.0671", 1, "21277270421106037"), // 0.671% inflation → ~0.02128 tokens
            ("0.2500", "0.0424", 1, "33612379502790461"), // 1.06% inflation → ~0.03361 tokens
            ("0.5000", "0.0300", 1, "47564687975646879"), // 1.5% inflation → ~0.04756 tokens
            ("0.7500", "0.0245", 1, "58266742770167427"), // 1.8375% inflation → ~0.05827 tokens
            ("1.0000", "0.0212", 1, "67224759005580923"), // 2.12% inflation → ~0.06722 tokens
            // --- Block time: 2000 ms (2 seconds) ---
            ("0.0000", "0.2121", 2000, "0"), // 0% staked → inflation = 0 → 0 tokens
            ("0.0050", "0.2121", 2000, "672564687975646880"), // 0.105% inflation → ~0.67256 tokens
            ("0.0100", "0.2121", 2000, "1345129375951293760"), // 0.2121% inflation → ~1.34513 tokens
            ("0.0250", "0.1342", 2000, "2127727042110603754"), // 0.3355% inflation → ~2.12773 tokens
            ("0.0500", "0.0949", 2000, "3009259259259259259"), // 0.4745% inflation → ~3.00926 tokens
            ("0.1000", "0.0671", 2000, "4255454084221207509"), // 0.671% inflation → ~4.25545 tokens
            ("0.2500", "0.0424", 2000, "6722475900558092339"), // 1.06% inflation → ~6.72248 tokens
            ("0.5000", "0.0300", 2000, "9512937595129375951"), // 1.5% inflation → ~9.51294 tokens
            ("0.7500", "0.0245", 2000, "11653348554033485540"), // 1.8375% inflation → ~11.65335 tokens
            ("1.0000", "0.0212", 2000, "13444951801116184678"), // 2.12% inflation → ~13.44495 tokens
            // --- Block time: 10000 ms (10 seconds) ---
            ("0.0000", "0.2121", 10000, "0"), // 0% staked → inflation = 0 → 0 tokens
            ("0.0050", "0.2121", 10000, "3362823439878234400"), // 0.105% inflation → ~3.36 tokens
            ("0.0100", "0.2121", 10000, "6725646879756468800"), // 0.2121% inflation → ~6.73 tokens
            ("0.0250", "0.1342", 10000, "10638635210553018770"), // 0.3355% inflation → ~10.64 tokens
            ("0.0500", "0.0949", 10000, "15046296296296296295"), // 0.4745% inflation → ~15.05 tokens
            ("0.1000", "0.0671", 10000, "21277270421106037545"), // 0.671% inflation → ~21.28 tokens
            ("0.2500", "0.0424", 10000, "33612379502790461695"), // 1.06% inflation → ~33.61 tokens
            ("0.5000", "0.0300", 10000, "47564687975646879755"), // 1.5% inflation → ~47.56 tokens
            ("0.7500", "0.0245", 10000, "58266742770167427700"), // 1.8375% inflation → ~58.27 tokens
            ("1.0000", "0.0212", 10000, "67224759005580923390"), // 2.12% inflation → ~67.22 tokens
        ];

        let tolerance = U256::from(100_000_000_000_000_000u128); // 0.1 token

        for (p, rp, avg_block_time_ms, expected_reward) in test_cases {
            let p = BigDecimal::from_str(p).unwrap();
            let total_stake_bd = (&p * &total_supply_bd).round(0);
            println!("total_stake_bd={total_stake_bd}");

            let total_stake = U256::from_str(&total_stake_bd.to_plain_string()).unwrap();
            let expected_reward = U256::from_str(expected_reward).unwrap();

            let epoch = EpochNumber::new(0);
            let actual_reward =
                compute_block_reward(epoch, total_supply, total_stake, avg_block_time_ms)
                    .unwrap()
                    .0;

            let diff = if actual_reward > expected_reward {
                actual_reward - expected_reward
            } else {
                expected_reward - actual_reward
            };

            assert!(
                diff <= tolerance,
                "Reward mismatch for p = {p}, R(p) = {rp}, block_time = {avg_block_time_ms}: \
                 expected = {expected_reward}, actual = {actual_reward}, diff = {diff}"
            );
        }
    }

    // Uses V2 events where available. Delegate and CommissionUpdate don't have V2 versions.
    #[derive(Debug, Clone, Copy)]
    enum EventType {
        Delegate,
        Undelegate,
        KeyUpdate,
        CommissionUpdate,
        Exit,
        X25519KeyUpdate,
        P2pAddrUpdate,
    }

    // Regression for PR #3903: validators with invalid signatures used to be dropped during
    // registration, so any later event targeting them failed with ValidatorNotFound and broke
    // stake table reconstruction. Now they're stored with authenticated=false and subsequent
    // events must succeed against them (though they stay out of the active consensus set).
    #[rstest]
    #[case::delegate(EventType::Delegate)]
    #[case::undelegate(EventType::Undelegate)]
    #[case::key_update(EventType::KeyUpdate)]
    #[case::commission_update(EventType::CommissionUpdate)]
    #[case::exit(EventType::Exit)]
    #[case::x25519_key_update(EventType::X25519KeyUpdate)]
    #[case::p2p_addr_update(EventType::P2pAddrUpdate)]
    fn test_events_targeting_unauthenticated_validator(
        #[case] event_type: EventType,
    ) -> anyhow::Result<()> {
        let mut state = StakeTableState::default();
        let mut val = TestValidator::random();
        val.bls_sig = Default::default();
        state.apply_event(StakeTableEvent::RegisterV2((&val).into()))??;

        let validator = state.validators().get(&val.account).context("validator")?;
        assert!(!validator.authenticated);

        let delegator = Address::random();
        let initial_amount = U256::from(1000);
        state.apply_event(StakeTableEvent::Delegate(Delegated {
            delegator,
            validator: val.account,
            amount: initial_amount,
        }))??;

        match event_type {
            EventType::Delegate => {
                let new_delegator = Address::random();
                let amount = U256::from(500);
                state.apply_event(StakeTableEvent::Delegate(Delegated {
                    delegator: new_delegator,
                    validator: val.account,
                    amount,
                }))??;

                let validator = state.validators().get(&val.account).context("validator")?;
                assert_eq!(validator.stake, initial_amount + amount);
                assert_eq!(
                    validator.delegators.get(&new_delegator).cloned(),
                    Some(amount)
                );
            },
            EventType::Undelegate => {
                let undelegate_amount = U256::from(300);
                state.apply_event(StakeTableEvent::UndelegateV2(UndelegatedV2 {
                    delegator,
                    validator: val.account,
                    undelegationId: 1,
                    amount: undelegate_amount,
                    unlocksAt: U256::from(1000u64),
                }))??;

                let validator = state.validators().get(&val.account).context("validator")?;
                assert_eq!(validator.stake, initial_amount - undelegate_amount);
                assert_eq!(
                    validator.delegators.get(&delegator).cloned(),
                    Some(initial_amount - undelegate_amount)
                );
            },
            EventType::KeyUpdate => {
                let new_keys = val.randomize_keys();
                state.apply_event(StakeTableEvent::KeyUpdateV2((&new_keys).into()))??;

                let validator = state.validators().get(&val.account).context("validator")?;
                let expected_bls =
                    BLSPubKey::try_from(new_keys.bls_vk).expect("valid test BLS key");
                let expected_schnorr =
                    SchnorrPubKey::try_from(new_keys.schnorr_vk).expect("valid test Schnorr key");
                assert_eq!(validator.stake_table_key.as_ref(), Some(&expected_bls));
                assert_eq!(validator.state_ver_key.as_ref(), Some(&expected_schnorr));
                // KeyUpdateV2 authenticates signatures, so on success the validator
                // is promoted to `authenticated=true`, even if a prior registration
                // left it unauthenticated.
                assert!(validator.authenticated);
            },
            EventType::CommissionUpdate => {
                let new_commission: u16 = 5000;
                state.apply_event(StakeTableEvent::CommissionUpdate(CommissionUpdated {
                    validator: val.account,
                    timestamp: Default::default(),
                    oldCommission: val.commission,
                    newCommission: new_commission,
                }))??;

                let validator = state.validators().get(&val.account).context("validator")?;
                assert_eq!(validator.commission, new_commission);
            },
            EventType::Exit => {
                state.apply_event(StakeTableEvent::DeregisterV2(ValidatorExitV2 {
                    validator: val.account,
                    unlocksAt: U256::from(1000u64),
                }))??;

                assert!(!state.validators().contains_key(&val.account));
                return Ok(());
            },
            EventType::X25519KeyUpdate => {
                let new_x25519_key = [99u8; 32];
                state.apply_event(val.x25519_update(new_x25519_key))??;

                let validator = state.validators().get(&val.account).context("validator")?;
                let expected = x25519::PublicKey::try_from(new_x25519_key.as_slice())
                    .expect("valid x25519 key");
                assert_eq!(validator.x25519_key, Some(expected));
                assert!(!validator.authenticated);
            },
            EventType::P2pAddrUpdate => {
                state.apply_event(val.p2p_update("10.0.0.1:9000"))??;

                let validator = state.validators().get(&val.account).context("validator")?;
                let expected: NetAddr = "10.0.0.1:9000".parse().expect("valid p2p addr");
                assert_eq!(validator.p2p_addr, Some(expected));
                assert!(!validator.authenticated);
            },
        }

        // For most event types the validator is still unauthenticated and is
        // filtered out of the active set. The KeyUpdate case is the exception:
        // KeyUpdateV2 verifies signatures and promotes the validator to
        // `authenticated=true`, so it becomes eligible for selection.
        let active = select_active_validator_set(state.validators(), EPOCH_VERSION);
        match event_type {
            EventType::KeyUpdate => match active {
                Ok(map) => assert!(map.contains_key(&val.account)),
                Err(e) => bail!("expected validator to be selected after KeyUpdate, got {e}"),
            },
            _ => match active {
                Err(StakeTableError::NoValidValidators) => {},
                Err(e) => bail!("Unexpected error: {e}"),
                Ok(map) => assert!(!map.contains_key(&val.account)),
            },
        }
        Ok(())
    }

    #[test]
    fn test_register_v3_sets_x25519_and_p2p() -> anyhow::Result<()> {
        let val = TestValidator::random();

        let mut state = StakeTableState::default();
        state.apply_event(StakeTableEvent::RegisterV3((&val).into()))??;

        let registered = state.validators().get(&val.account).unwrap();
        assert!(registered.authenticated);

        let expected_x25519 =
            x25519::PublicKey::try_from(val.x25519_key.as_slice()).expect("valid x25519 key");
        assert_eq!(registered.x25519_key, Some(expected_x25519));

        let expected_p2p: NetAddr = val.p2p_addr.parse().expect("valid p2p addr");
        assert_eq!(registered.p2p_addr, Some(expected_p2p));

        Ok(())
    }

    #[test]
    fn test_register_v3_invalid_sig() -> anyhow::Result<()> {
        let val = TestValidator::random();
        let other = TestValidator::random();

        // Build a V3 registration with val's keys but other's BLS sig (mismatched)
        let bad_val = TestValidator {
            bls_sig: other.bls_sig,
            ..val.clone()
        };
        let event = StakeTableEvent::RegisterV3((&bad_val).into());

        let mut state = StakeTableState::default();
        state.apply_event(event)??;

        let registered = state.validators().get(&val.account).unwrap();
        assert!(!registered.authenticated);

        Ok(())
    }

    #[test]
    fn test_register_v3_hostname_p2p() -> anyhow::Result<()> {
        let val = TestValidator::random();

        let mut state = StakeTableState::default();
        // Empty p2p addr: NetAddr parses it as Name("", 0) which is still Some.
        // Non-IP strings become NetAddr::Name variant.
        let val = val.with_p2p_addr("my-host:9000");
        state.apply_event(StakeTableEvent::RegisterV3((&val).into()))??;

        let registered = state.validators().get(&val.account).unwrap();
        let expected_p2p: NetAddr = "my-host:9000".parse().unwrap();
        assert_eq!(registered.p2p_addr, Some(expected_p2p));

        Ok(())
    }

    #[test]
    fn test_register_v3_invalid_p2p_addr_degrades_to_none() -> anyhow::Result<()> {
        let val = TestValidator::random();

        let mut state = StakeTableState::default();
        let val = val.with_p2p_addr("host:notaport");
        state.apply_event(StakeTableEvent::RegisterV3((&val).into()))??;

        let registered = state.validators().get(&val.account).unwrap();
        assert_eq!(registered.p2p_addr, None);

        Ok(())
    }

    #[test]
    fn test_x25519_key_update_sets_value() -> anyhow::Result<()> {
        let val = TestValidator::random();

        let mut state = StakeTableState::default();
        state.apply_event(StakeTableEvent::RegisterV2((&val).into()))??;

        assert_eq!(
            state.validators().get(&val.account).unwrap().x25519_key,
            None
        );

        let x25519_key = [99u8; 32];
        state.apply_event(val.x25519_update(x25519_key))??;

        let registered = state.validators().get(&val.account).unwrap();
        let expected_x25519 =
            x25519::PublicKey::try_from(x25519_key.as_slice()).expect("valid x25519 key");
        assert_eq!(registered.x25519_key, Some(expected_x25519));

        Ok(())
    }

    #[test]
    fn test_p2p_addr_update_sets_value() -> anyhow::Result<()> {
        let val = TestValidator::random();

        let mut state = StakeTableState::default();
        state.apply_event(StakeTableEvent::RegisterV2((&val).into()))??;

        assert_eq!(state.validators().get(&val.account).unwrap().p2p_addr, None);

        let p2p_addr = "10.0.0.1:8080";
        state.apply_event(val.p2p_update(p2p_addr))??;

        let registered = state.validators().get(&val.account).unwrap();
        let expected_p2p: NetAddr = p2p_addr.parse().expect("valid p2p addr");
        assert_eq!(registered.p2p_addr, Some(expected_p2p));

        Ok(())
    }

    #[test]
    fn test_p2p_addr_unparsable_sets_none() -> anyhow::Result<()> {
        let val = TestValidator::random();

        let mut state = StakeTableState::default();
        state.apply_event(StakeTableEvent::RegisterV2((&val).into()))??;

        // Set a valid address first.
        state.apply_event(val.p2p_update("10.0.0.1:8080"))??;
        assert!(
            state
                .validators()
                .get(&val.account)
                .unwrap()
                .p2p_addr
                .is_some()
        );

        // An address with an invalid port that Rust's NetAddr parser rejects degrades to None.
        state.apply_event(val.p2p_update("host:notaport"))??;
        assert_eq!(state.validators().get(&val.account).unwrap().p2p_addr, None);

        Ok(())
    }

    #[test]
    fn test_x25519_key_update_unknown_validator() {
        let mut state = StakeTableState::default();
        let unknown = TestValidator::random();

        let result = state.apply_event(unknown.x25519_update([1u8; 32]));
        assert_matches!(
            result,
            Err(StakeTableError::ValidatorNotFound(addr)) if addr == unknown.account
        );
    }

    #[test]
    fn test_p2p_addr_update_unknown_validator() {
        let mut state = StakeTableState::default();
        let unknown = TestValidator::random();

        let result = state.apply_event(unknown.p2p_update("127.0.0.1:9000"));
        assert_matches!(
            result,
            Err(StakeTableError::ValidatorNotFound(addr)) if addr == unknown.account
        );
    }

    #[test]
    fn test_x25519_key_update_duplicate() -> anyhow::Result<()> {
        let shared_key = [55u8; 32];
        let val1 = TestValidator::random().with_x25519_key(shared_key);
        let val2 = TestValidator::random().with_x25519_key([2u8; 32]);

        let mut state = StakeTableState::default();
        // Register both validators via V3
        state.apply_event(StakeTableEvent::RegisterV3((&val1).into()))??;
        state.apply_event(StakeTableEvent::RegisterV3((&val2).into()))??;

        // Try to update val2's x25519 key to the same as val1's
        let result = state.apply_event(val2.x25519_update(shared_key));
        assert_matches!(result, Err(StakeTableError::X25519KeyAlreadyUsed(_)));

        Ok(())
    }

    #[test]
    fn test_p2p_addr_update_hostname() -> anyhow::Result<()> {
        let val = TestValidator::random();

        let mut state = StakeTableState::default();
        state.apply_event(StakeTableEvent::RegisterV2((&val).into()))??;

        state.apply_event(val.p2p_update("my-node.example.com:9000"))??;

        let registered = state.validators().get(&val.account).unwrap();
        let expected_p2p: NetAddr = "my-node.example.com:9000".parse().unwrap();
        assert_eq!(registered.p2p_addr, Some(expected_p2p));

        Ok(())
    }

    #[test]
    fn test_register_v3_duplicate_bls_key() -> anyhow::Result<()> {
        let val1 = TestValidator::random();
        let mut val2 = TestValidator::random();
        val2.bls_vk = val1.bls_vk;

        let mut state = StakeTableState::default();
        state.apply_event(StakeTableEvent::RegisterV3((&val1).into()))??;
        let result = state.apply_event(StakeTableEvent::RegisterV3((&val2).into()));
        assert_matches!(result, Err(StakeTableError::BlsKeyAlreadyUsed(_)));

        Ok(())
    }

    #[test]
    fn test_register_v2_duplicate_schnorr_key_is_unauthenticated() -> anyhow::Result<()> {
        let val1 = TestValidator::random();
        let mut val2 = TestValidator::random();
        val2.schnorr_vk = val1.schnorr_vk;

        let mut state = StakeTableState::default();
        state.apply_event(StakeTableEvent::RegisterV2((&val1).into()))??;
        state.apply_event(StakeTableEvent::RegisterV2((&val2).into()))??;

        let registered = state.validators().get(&val2.account).expect("present");
        assert!(!registered.authenticated);
        assert!(registered.state_ver_key.is_none());
        assert_excluded_from_active_set(&state, val2.account);

        Ok(())
    }

    #[test]
    fn test_register_v3_duplicate_schnorr_key_is_unauthenticated() -> anyhow::Result<()> {
        let val1 = TestValidator::random();
        let mut val2 = TestValidator::random();
        val2.schnorr_vk = val1.schnorr_vk;

        let mut state = StakeTableState::default();
        state.apply_event(StakeTableEvent::RegisterV3((&val1).into()))??;
        state.apply_event(StakeTableEvent::RegisterV3((&val2).into()))??;

        let registered = state.validators().get(&val2.account).expect("present");
        assert!(!registered.authenticated);
        assert!(registered.state_ver_key.is_none());
        assert_excluded_from_active_set(&state, val2.account);

        Ok(())
    }

    #[test]
    fn test_register_v3_reusing_v1_schnorr_key_keeps_both_validators() -> anyhow::Result<()> {
        let v1 = TestValidator::random();
        let mut v3 = TestValidator::random();
        v3.schnorr_vk = v1.schnorr_vk;

        let events = Vec::from([
            StakeTableEvent::Register((&v1).into()),
            StakeTableEvent::RegisterV3((&v3).into()),
        ]);
        let (validators, _) = validators_from_l1_events(events.into_iter())?;

        let first = validators.get(&v1.account).expect("present");
        assert!(first.authenticated);
        assert!(first.state_ver_key.is_some());

        let second = validators.get(&v3.account).expect("present");
        assert!(!second.authenticated);
        assert!(second.state_ver_key.is_none());

        Ok(())
    }

    #[test]
    fn test_register_v3_duplicate_x25519_key() -> anyhow::Result<()> {
        let shared_x25519 = [7u8; 32];
        let val1 = TestValidator::random().with_x25519_key(shared_x25519);
        let val2 = TestValidator::random().with_x25519_key(shared_x25519);

        let mut state = StakeTableState::default();
        state.apply_event(StakeTableEvent::RegisterV3((&val1).into()))??;
        let result = state.apply_event(StakeTableEvent::RegisterV3((&val2).into()));
        assert_matches!(result, Err(StakeTableError::X25519KeyAlreadyUsed(_)));

        Ok(())
    }

    #[test]
    fn test_register_v3_rejects_exited_validator() -> anyhow::Result<()> {
        let val = TestValidator::random();

        let mut state = StakeTableState::default();
        state.apply_event(StakeTableEvent::RegisterV3((&val).into()))??;
        state.apply_event(StakeTableEvent::DeregisterV2(ValidatorExitV2 {
            validator: val.account,
            unlocksAt: U256::from(1000u64),
        }))??;

        let result = state.apply_event(StakeTableEvent::RegisterV3((&val).into()));
        assert_matches!(
            result,
            Err(StakeTableError::ValidatorAlreadyExited(addr)) if addr == val.account
        );

        Ok(())
    }

    #[test]
    fn test_register_v3_zero_x25519_soft_fails() -> anyhow::Result<()> {
        let val = TestValidator::random().with_x25519_key([0u8; 32]);

        let mut state = StakeTableState::default();
        state.apply_event(StakeTableEvent::RegisterV3((&val).into()))??;

        let registered = state.validators().get(&val.account).unwrap();
        assert!(registered.x25519_key.is_none());
        assert!(state.used_x25519_keys().is_empty());

        Ok(())
    }

    #[test]
    fn test_x25519_key_update_zero_soft_fails() -> anyhow::Result<()> {
        let val = TestValidator::random();

        let mut state = StakeTableState::default();
        state.apply_event(StakeTableEvent::RegisterV3((&val).into()))??;

        state.apply_event(val.x25519_update([0u8; 32]))??;
        let registered = state.validators().get(&val.account).unwrap();
        assert!(registered.x25519_key.is_none());
        assert_eq!(state.used_x25519_keys().len(), 1);

        Ok(())
    }

    /// LE encoding of the curve25519 field prime 2^255 - 19: nonzero but
    /// rejected by the Rust parser as non-canonical.
    fn noncanonical_x25519_key() -> [u8; 32] {
        let mut key = [0xffu8; 32];
        key[0] = 0xed;
        key[31] = 0x7f;
        key
    }

    /// An invalid x25519 key must not halt event processing;
    /// the validator registers with `x25519_key: None`.
    #[test]
    fn test_register_v3_noncanonical_x25519_soft_fails() -> anyhow::Result<()> {
        let val = TestValidator::random().with_x25519_key(noncanonical_x25519_key());

        let mut state = StakeTableState::default();
        state.apply_event(StakeTableEvent::RegisterV3((&val).into()))??;

        let registered = state.validators().get(&val.account).unwrap();
        assert!(registered.x25519_key.is_none());
        assert!(state.used_x25519_keys().is_empty());

        Ok(())
    }

    /// An invalid x25519 key in an update must not halt event
    /// processing; the validator's key is cleared.
    #[test]
    fn test_x25519_key_update_noncanonical_soft_fails() -> anyhow::Result<()> {
        let val = TestValidator::random();

        let mut state = StakeTableState::default();
        state.apply_event(StakeTableEvent::RegisterV3((&val).into()))??;
        assert!(
            state
                .validators()
                .get(&val.account)
                .unwrap()
                .x25519_key
                .is_some()
        );

        state.apply_event(val.x25519_update(noncanonical_x25519_key()))??;

        let registered = state.validators().get(&val.account).unwrap();
        assert!(registered.x25519_key.is_none());
        assert_eq!(state.used_x25519_keys().len(), 1);

        state.apply_event(val.x25519_update([42u8; 32]))??;
        let registered = state.validators().get(&val.account).unwrap();
        assert!(registered.x25519_key.is_some());
        assert_eq!(state.used_x25519_keys().len(), 2);

        Ok(())
    }

    /// `used_x25519_keys` must be part of the state commitment. Without this,
    /// nodes diverging on x25519 uniqueness tracking would produce identical
    /// state hashes and the divergence would go undetected.
    #[test]
    fn test_state_commit_includes_used_x25519_keys() -> anyhow::Result<()> {
        let val = TestValidator::random();

        let mut state_without = StakeTableState::default();
        state_without.apply_event(StakeTableEvent::RegisterV2((&val).into()))??;

        let mut state_with = state_without.clone();
        state_with
            .used_x25519_keys
            .insert(x25519::PublicKey::try_from([7u8; 32].as_slice()).unwrap());

        assert_ne!(state_without.commit(), state_with.commit());
        Ok(())
    }

    // --- NEW_PROTOCOL_VERSION selection filter tests ---

    /// Construct a `RegisteredValidator` with both x25519_key and p2p_addr populated.
    fn complete_mock_validator() -> RegisteredValidator<BLSPubKey> {
        let mut v = RegisteredValidator::<BLSPubKey>::mock();
        v.x25519_key = Some(x25519::PublicKey::try_from([42u8; 32].as_slice()).unwrap());
        v.p2p_addr = Some("127.0.0.1:9000".parse().unwrap());
        v
    }

    /// Pre-upgrade: validators with missing x25519/p2p fields must still be selected.
    #[test]
    fn test_select_pre_upgrade_includes_validators_missing_network_info() {
        let mut map = RegisteredValidatorMap::new();

        let incomplete = RegisteredValidator::<BLSPubKey>::mock();
        assert!(incomplete.x25519_key.is_none());
        assert!(incomplete.p2p_addr.is_none());
        map.insert(incomplete.account, incomplete.clone());

        let complete = complete_mock_validator();
        map.insert(complete.account, complete.clone());

        let active = select_active_validator_set(&map, EPOCH_VERSION).unwrap();
        assert!(active.contains_key(&incomplete.account));
        assert!(active.contains_key(&complete.account));
    }

    /// Post-upgrade: validator missing x25519_key is filtered out.
    #[test]
    fn test_select_post_upgrade_excludes_missing_x25519() {
        let mut map = RegisteredValidatorMap::new();

        let mut missing_x25519 = complete_mock_validator();
        missing_x25519.x25519_key = None;
        map.insert(missing_x25519.account, missing_x25519.clone());

        let complete = complete_mock_validator();
        map.insert(complete.account, complete.clone());

        let active = select_active_validator_set(&map, NEW_PROTOCOL_VERSION).unwrap();
        assert!(!active.contains_key(&missing_x25519.account));
        assert!(active.contains_key(&complete.account));
    }

    /// Post-upgrade: validator missing p2p_addr is filtered out.
    #[test]
    fn test_select_post_upgrade_excludes_missing_p2p() {
        let mut map = RegisteredValidatorMap::new();

        let mut missing_p2p = complete_mock_validator();
        missing_p2p.p2p_addr = None;
        map.insert(missing_p2p.account, missing_p2p.clone());

        let complete = complete_mock_validator();
        map.insert(complete.account, complete.clone());

        let active = select_active_validator_set(&map, NEW_PROTOCOL_VERSION).unwrap();
        assert!(!active.contains_key(&missing_p2p.account));
        assert!(active.contains_key(&complete.account));
    }

    /// Post-upgrade: a p2p address nobody can dial counts as missing, before the upgrade it
    /// doesn't matter.
    #[test]
    fn test_select_post_upgrade_excludes_invalid_p2p() {
        let mut map = RegisteredValidatorMap::new();

        let mut invalid_p2p = complete_mock_validator();
        invalid_p2p.p2p_addr = Some("[[a]:b]:80".parse().unwrap());
        map.insert(invalid_p2p.account, invalid_p2p.clone());

        let complete = complete_mock_validator();
        map.insert(complete.account, complete.clone());

        let active = select_active_validator_set(&map, NEW_PROTOCOL_VERSION).unwrap();
        assert!(!active.contains_key(&invalid_p2p.account));
        assert!(active.contains_key(&complete.account));

        let active = select_active_validator_set(&map, EPOCH_VERSION).unwrap();
        assert!(active.contains_key(&invalid_p2p.account));
    }

    /// Post-upgrade: a single complete validator is kept.
    #[test]
    fn test_select_post_upgrade_keeps_complete() {
        let mut map = RegisteredValidatorMap::new();
        let complete = complete_mock_validator();
        map.insert(complete.account, complete.clone());

        let active = select_active_validator_set(&map, NEW_PROTOCOL_VERSION).unwrap();
        assert!(active.contains_key(&complete.account));
    }

    /// Post-upgrade: if all validators are incomplete, selection returns
    /// `NoValidValidators`.
    #[test]
    fn test_select_post_upgrade_all_incomplete_fails() {
        let mut map = RegisteredValidatorMap::new();
        for _ in 0..5 {
            let v = RegisteredValidator::<BLSPubKey>::mock();
            map.insert(v.account, v);
        }

        let result = select_active_validator_set(&map, NEW_PROTOCOL_VERSION);
        assert_matches!(result, Err(StakeTableError::NoValidValidators));
    }

    /// Post-upgrade: when more than MAX_VALIDATORS complete validators exist alongside
    /// incomplete ones, only complete validators appear in the result and the count is
    /// clamped to MAX_VALIDATORS.
    #[test]
    fn test_select_post_upgrade_top_n_only_complete() {
        let mut map = RegisteredValidatorMap::new();
        let mut complete_accounts = HashSet::new();
        let mut incomplete_accounts = HashSet::new();

        // Build MAX_VALIDATORS + 50 validators, alternating complete/incomplete. Give
        // complete validators higher stake than incomplete ones so both the filter and
        // the stake-based top-N truncation cleanly pick complete ones.
        for i in 0..(MAX_VALIDATORS + 50) {
            if i % 2 == 0 {
                let mut v = complete_mock_validator();
                v.stake = U256::from(1_000_000_000_u64 + i as u64);
                complete_accounts.insert(v.account);
                map.insert(v.account, v);
            } else {
                let mut v = RegisteredValidator::<BLSPubKey>::mock();
                v.stake = U256::from(10_u64);
                incomplete_accounts.insert(v.account);
                map.insert(v.account, v);
            }
        }

        let active = select_active_validator_set(&map, NEW_PROTOCOL_VERSION).unwrap();

        assert!(
            active.len() <= MAX_VALIDATORS,
            "active has {} validators, expected at most {}",
            active.len(),
            MAX_VALIDATORS
        );
        for addr in active.keys() {
            assert!(
                complete_accounts.contains(addr),
                "incomplete validator {addr:?} ended up in active set"
            );
            assert!(!incomplete_accounts.contains(addr));
        }
    }

    /// Verify the version boundary: the filter only kicks in at/after
    /// `NEW_PROTOCOL_VERSION`. A validator missing the x25519 key must be retained at
    /// every prior version and rejected at `NEW_PROTOCOL_VERSION`.
    #[test]
    fn test_select_version_boundary() {
        let mut v = complete_mock_validator();
        v.x25519_key = None;
        let mut map = RegisteredValidatorMap::new();
        map.insert(v.account, v.clone());

        for protocol_version in [
            EPOCH_VERSION,
            DRB_AND_HEADER_UPGRADE_VERSION,
            EPOCH_REWARD_VERSION,
        ] {
            let active = select_active_validator_set(&map, protocol_version).unwrap();
            assert!(
                active.contains_key(&v.account),
                "missing x25519 validator should be included at protocol version \
                 {protocol_version}",
            );
        }

        let result = select_active_validator_set(&map, NEW_PROTOCOL_VERSION);
        assert_matches!(result, Err(StakeTableError::NoValidValidators));
    }

    /// A complete validator with `stake`, delegated by a single delegator.
    fn staked_mock_validator(stake: u64) -> RegisteredValidator<BLSPubKey> {
        let mut v = complete_mock_validator();
        v.stake = U256::from(stake);
        v.delegators = [(Address::random(), v.stake)].into_iter().collect();
        v
    }

    /// The candidates, registered in the order given.
    fn registered(order: &[&RegisteredValidator<BLSPubKey>]) -> RegisteredValidatorMap {
        order.iter().map(|v| (v.account, (*v).clone())).collect()
    }

    /// From the canonical order on, the selected validators and the order they are listed in
    /// depend only on the candidates, not on the order they registered in.
    #[test]
    fn test_select_canonical_order_ignores_registration_order() {
        let validators: Vec<_> = [3, 1, 2, 2, 1]
            .into_iter()
            .map(staked_mock_validator)
            .collect();
        let forward: Vec<_> = validators.iter().collect();
        let backward: Vec<_> = validators.iter().rev().collect();

        let select = |order: &[&RegisteredValidator<BLSPubKey>]| {
            select_active_validator_set(&registered(order), CANONICAL_STAKE_TABLE_ORDER_VERSION)
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>()
        };
        let active = select(&forward);
        assert_eq!(active, select(&backward));
        assert!(active.is_sorted_by_key(|(address, _)| *address));
    }

    /// When stakes tie at the cut-off, the validator with the lower address is selected from
    /// the canonical order on, and the one that registered first before it.
    #[test]
    fn test_select_canonical_order_breaks_cutoff_ties_by_address() {
        let others: Vec<_> = (0..MAX_VALIDATORS - 1)
            .map(|_| staked_mock_validator(2))
            .collect();
        let (low, high) = {
            let a = staked_mock_validator(1);
            let b = staked_mock_validator(1);
            if a.account < b.account {
                (a, b)
            } else {
                (b, a)
            }
        };
        let mut order: Vec<_> = others.iter().collect();
        order.extend([&high, &low]);
        let candidates = registered(&order);

        let canonical =
            select_active_validator_set(&candidates, CANONICAL_STAKE_TABLE_ORDER_VERSION).unwrap();
        assert!(canonical.contains_key(&low.account) && !canonical.contains_key(&high.account));

        let before = select_active_validator_set(&candidates, NEW_PROTOCOL_VERSION).unwrap();
        assert!(before.contains_key(&high.account) && !before.contains_key(&low.account));
    }

    /// Integration test: a RegisterV3 event with an unparsable p2p address results in
    /// `p2p_addr: None`, which is accepted pre-upgrade and rejected post-upgrade.
    #[test]
    fn test_p2p_parse_fail_pre_upgrade_included_post_upgrade_excluded() -> anyhow::Result<()> {
        let val = TestValidator::random().with_p2p_addr("host:notaport");

        let mut state = StakeTableState::default();
        state.apply_event(StakeTableEvent::RegisterV3((&val).into()))??;
        // Delegate so the validator passes the stake/delegator checks.
        state.apply_event(StakeTableEvent::Delegate(Delegated {
            delegator: Address::random(),
            validator: val.account,
            amount: U256::from(100),
        }))??;

        let registered = state.validators().get(&val.account).unwrap();
        assert_eq!(registered.p2p_addr, None);

        // Pre-upgrade: the validator is selected.
        let pre = select_active_validator_set(state.validators(), EPOCH_VERSION).unwrap();
        assert!(pre.contains_key(&val.account));

        // Post-upgrade: the sole validator is filtered out, so selection fails.
        let post = select_active_validator_set(state.validators(), NEW_PROTOCOL_VERSION);
        assert_matches!(post, Err(StakeTableError::NoValidValidators));

        Ok(())
    }

    #[test]
    fn test_register_v1_zero_g2_excluded_from_active_set() {
        let account = Address::random();
        let mut state = StakeTableState::default();
        state
            .apply_event(StakeTableEvent::Register(ValidatorRegistered {
                account,
                blsVk: zero_g2(),
                schnorrVk: StateKeyPair::generate().ver_key().into(),
                commission: 0,
            }))
            .unwrap()
            .unwrap();

        let v = state.validators().get(&account).expect("present");
        assert!(v.stake_table_key.is_none());
        assert!(!v.authenticated);

        state
            .apply_event(StakeTableEvent::Delegate(Delegated {
                delegator: Address::random(),
                validator: account,
                amount: U256::from(100),
            }))
            .unwrap()
            .unwrap();

        match select_active_validator_set(state.validators(), EPOCH_VERSION) {
            Err(StakeTableError::NoValidValidators) => {},
            Ok(map) => assert!(map.get(&account).is_none()),
            Err(e) => panic!("unexpected error: {e}"),
        }
    }

    #[test]
    fn test_register_v2_zero_g2_excluded_from_active_set() {
        let account = Address::random();
        let mut state = StakeTableState::default();
        state
            .apply_event(StakeTableEvent::RegisterV2(ValidatorRegisteredV2 {
                account,
                blsVK: zero_g2(),
                schnorrVK: StateKeyPair::generate().ver_key().into(),
                commission: 0,
                blsSig: zero_g1().into(),
                schnorrSig: Bytes::default(),
                metadataUri: String::new(),
            }))
            .unwrap()
            .unwrap();

        let v = state.validators().get(&account).expect("present");
        assert!(v.stake_table_key.is_none());
        assert!(!v.authenticated);

        state
            .apply_event(StakeTableEvent::Delegate(Delegated {
                delegator: Address::random(),
                validator: account,
                amount: U256::from(100),
            }))
            .unwrap()
            .unwrap();

        match select_active_validator_set(state.validators(), EPOCH_VERSION) {
            Err(StakeTableError::NoValidValidators) => {},
            Ok(map) => assert!(map.get(&account).is_none()),
            Err(e) => panic!("unexpected error: {e}"),
        }
    }

    #[test]
    fn test_register_v3_zero_g2_excluded_from_active_set() {
        let val = TestValidator::random();
        let account = val.account;
        let mut state = StakeTableState::default();
        state
            .apply_event(StakeTableEvent::RegisterV3(register_v3_with_bls(
                &val,
                zero_g2(),
            )))
            .unwrap()
            .unwrap();

        let v = state.validators().get(&account).expect("present");
        assert!(v.stake_table_key.is_none());
        assert!(!v.authenticated);

        state
            .apply_event(StakeTableEvent::Delegate(Delegated {
                delegator: Address::random(),
                validator: account,
                amount: U256::from(100),
            }))
            .unwrap()
            .unwrap();

        assert_excluded_from_active_set(&state, account);
    }

    fn zero_schnorr() -> hotshot_contract_adapter::sol_types::EdOnBN254PointSol {
        hotshot_contract_adapter::sol_types::EdOnBN254PointSol {
            x: U256::ZERO,
            y: U256::ZERO,
        }
    }

    /// The twisted Edwards identity (0, 1): on-curve and in-subgroup but not a
    /// valid key.
    fn identity_schnorr() -> hotshot_contract_adapter::sol_types::EdOnBN254PointSol {
        hotshot_contract_adapter::sol_types::EdOnBN254PointSol {
            x: U256::ZERO,
            y: U256::from(1),
        }
    }

    /// Build a valid V3 registration for `val` but overwrite `blsVK` with a poison value.
    /// The blsSig is for the original key so `authenticate()` will also fail, which is
    /// fine: the BLS key is unparsable regardless.
    fn register_v3_with_bls(val: &TestValidator, bls: G2PointSol) -> ValidatorRegisteredV3 {
        let mut reg = ValidatorRegisteredV3::from(val);
        reg.blsVK = bls;
        reg
    }

    /// Check that `account` is excluded from the active validator set.
    fn assert_excluded_from_active_set(state: &StakeTableState, account: Address) {
        match select_active_validator_set(state.validators(), EPOCH_VERSION) {
            Err(StakeTableError::NoValidValidators) => {},
            Ok(map) => assert!(map.get(&account).is_none()),
            Err(e) => panic!("unexpected error: {e}"),
        }
    }

    #[test]
    fn test_register_v1_identity_schnorr_excluded_from_active_set() {
        let account = Address::random();
        let bls: G2PointSol = BLSPubKey::generated_from_seed_indexed([8u8; 32], 0)
            .0
            .into();
        let mut state = StakeTableState::default();
        state
            .apply_event(StakeTableEvent::Register(ValidatorRegistered {
                account,
                blsVk: bls,
                schnorrVk: identity_schnorr(),
                commission: 0,
            }))
            .unwrap()
            .unwrap();

        let v = state.validators().get(&account).expect("present");
        assert!(
            !v.authenticated,
            "validator with identity schnorr key must be unauthenticated"
        );
        assert!(v.state_ver_key.is_none());

        state
            .apply_event(StakeTableEvent::Delegate(Delegated {
                delegator: Address::random(),
                validator: account,
                amount: U256::from(100),
            }))
            .unwrap()
            .unwrap();

        match select_active_validator_set(state.validators(), EPOCH_VERSION) {
            Err(StakeTableError::NoValidValidators) => {},
            Ok(map) => assert!(map.get(&account).is_none()),
            Err(e) => panic!("unexpected error: {e}"),
        }
    }

    #[test]
    fn test_register_v1_invalid_schnorr_excluded_from_active_set() {
        let account = Address::random();
        let bls: G2PointSol = BLSPubKey::generated_from_seed_indexed([9u8; 32], 0)
            .0
            .into();
        let mut state = StakeTableState::default();
        state
            .apply_event(StakeTableEvent::Register(ValidatorRegistered {
                account,
                blsVk: bls,
                schnorrVk: zero_schnorr(),
                commission: 0,
            }))
            .unwrap()
            .unwrap();

        let v = state.validators().get(&account).expect("present");
        assert!(
            !v.authenticated,
            "validator with zero schnorr key must be unauthenticated"
        );

        state
            .apply_event(StakeTableEvent::Delegate(Delegated {
                delegator: Address::random(),
                validator: account,
                amount: U256::from(100),
            }))
            .unwrap()
            .unwrap();

        match select_active_validator_set(state.validators(), EPOCH_VERSION) {
            Err(StakeTableError::NoValidValidators) => {},
            Ok(map) => assert!(map.get(&account).is_none()),
            Err(e) => panic!("unexpected error: {e}"),
        }
    }

    #[test]
    fn test_register_v3_identity_schnorr_excluded_from_active_set() {
        let val = TestValidator::random();
        let account = val.account;
        let mut reg = ValidatorRegisteredV3::from(&val);
        reg.schnorrVK = identity_schnorr();
        let mut state = StakeTableState::default();
        state
            .apply_event(StakeTableEvent::RegisterV3(reg))
            .unwrap()
            .unwrap();

        let v = state.validators().get(&account).expect("present");
        assert!(
            !v.authenticated,
            "validator with identity schnorr key must be unauthenticated"
        );
        assert!(v.state_ver_key.is_none());

        state
            .apply_event(StakeTableEvent::Delegate(Delegated {
                delegator: Address::random(),
                validator: account,
                amount: U256::from(100),
            }))
            .unwrap()
            .unwrap();

        assert_excluded_from_active_set(&state, account);
    }

    #[test]
    fn test_register_v3_invalid_schnorr_excluded_from_active_set() {
        let val = TestValidator::random();
        let account = val.account;
        let mut reg = ValidatorRegisteredV3::from(&val);
        reg.schnorrVK = zero_schnorr();
        let mut state = StakeTableState::default();
        state
            .apply_event(StakeTableEvent::RegisterV3(reg))
            .unwrap()
            .unwrap();

        let v = state.validators().get(&account).expect("present");
        assert!(
            !v.authenticated,
            "validator with zero schnorr key must be unauthenticated"
        );
        assert!(v.state_ver_key.is_none());

        state
            .apply_event(StakeTableEvent::Delegate(Delegated {
                delegator: Address::random(),
                validator: account,
                amount: U256::from(100),
            }))
            .unwrap()
            .unwrap();

        assert_excluded_from_active_set(&state, account);
    }

    #[test]
    fn test_zero_bls_key_register_unauthenticated() {
        let account = Address::random();
        let schnorr_key_pair = StateKeyPair::generate();
        let mut state = StakeTableState::default();

        let reg_v2 = ValidatorRegisteredV2 {
            account,
            blsVK: zero_g2(),
            schnorrVK: schnorr_key_pair.ver_key().into(),
            commission: 0,
            blsSig: zero_g1().into(),
            schnorrSig: Bytes::default(),
            metadataUri: String::new(),
        };
        state
            .apply_event(StakeTableEvent::RegisterV2(reg_v2))
            .expect("no fatal error")
            .expect("registered as unauthenticated");
        let registered = state.validators().get(&account).expect("present");
        assert!(!registered.authenticated);
        assert!(registered.stake_table_key.is_none());
        assert!(AuthenticatedValidator::try_from(registered).is_err());

        // V1 Register on a fresh state takes the same path.
        let account_v1 = Address::random();
        let schnorr_v1 = StateKeyPair::generate();
        let mut state_v1 = StakeTableState::default();
        let reg_v1 = ValidatorRegistered {
            account: account_v1,
            blsVk: zero_g2(),
            schnorrVk: schnorr_v1.ver_key().into(),
            commission: 0,
        };
        state_v1
            .apply_event(StakeTableEvent::Register(reg_v1))
            .expect("no fatal error")
            .expect("registered as unauthenticated");
        let registered_v1 = state_v1.validators().get(&account_v1).expect("present");
        assert!(!registered_v1.authenticated);
        assert!(registered_v1.stake_table_key.is_none());

        // KeyUpdateV2 with unparsable key: soft skip, prior key preserved.
        let valid_val = TestValidator::random();
        state
            .apply_event(StakeTableEvent::RegisterV2((&valid_val).into()))
            .unwrap()
            .unwrap();
        let prior_key_v2 = state
            .validators()
            .get(&valid_val.account)
            .unwrap()
            .stake_table_key;
        let update = ConsensusKeysUpdatedV2 {
            account: valid_val.account,
            blsVK: zero_g2(),
            schnorrVK: schnorr_key_pair.ver_key().into(),
            blsSig: zero_g1().into(),
            schnorrSig: Bytes::default(),
        };
        assert_matches!(
            state.apply_event(StakeTableEvent::KeyUpdateV2(update)),
            Ok(Err(ExpectedStakeTableError::InvalidBlsKey))
        );
        assert_eq!(
            state
                .validators()
                .get(&valid_val.account)
                .unwrap()
                .stake_table_key,
            prior_key_v2
        );

        // V1 KeyUpdate keeps the skip-event behavior so the prior valid key is preserved.
        let valid_v1 = TestValidator::random();
        state_v1
            .apply_event(StakeTableEvent::Register((&valid_v1).into()))
            .unwrap()
            .unwrap();
        let prior_key = state_v1
            .validators()
            .get(&valid_v1.account)
            .unwrap()
            .stake_table_key;
        let update_v1 = ConsensusKeysUpdated {
            account: valid_v1.account,
            blsVK: zero_g2(),
            schnorrVK: schnorr_key_pair.ver_key().into(),
        };
        assert_matches!(
            state_v1.apply_event(StakeTableEvent::KeyUpdate(update_v1)),
            Ok(Err(ExpectedStakeTableError::InvalidBlsKey))
        );
        assert_eq!(
            state_v1
                .validators()
                .get(&valid_v1.account)
                .unwrap()
                .stake_table_key,
            prior_key
        );
    }

    /// Regression for the bug: a Register with an unparsable BLS key must
    /// leave the validator in the map so subsequent events to that account
    /// (delegations, exits) apply cleanly instead of hitting ValidatorNotFound.
    #[test]
    fn test_zero_bls_key_registered_unauthenticated_in_from_l1_events() {
        let valid_val = TestValidator::random();
        let poison_account = Address::random();
        let schnorr_key_pair = StateKeyPair::generate();

        let events = vec![
            StakeTableEvent::RegisterV2((&valid_val).into()),
            StakeTableEvent::RegisterV2(ValidatorRegisteredV2 {
                account: poison_account,
                blsVK: zero_g2(),
                schnorrVK: schnorr_key_pair.ver_key().into(),
                commission: 0,
                blsSig: zero_g1().into(),
                schnorrSig: Bytes::default(),
                metadataUri: String::new(),
            }),
            StakeTableEvent::Delegate(Delegated {
                delegator: Address::random(),
                validator: poison_account,
                amount: U256::from(10),
            }),
        ];

        let (validators, _) = validators_from_l1_events(events.into_iter()).expect("must not fail");
        let valid = validators
            .get(&valid_val.account)
            .expect("valid validator present");
        assert!(valid.authenticated);

        let poisoned = validators
            .get(&poison_account)
            .expect("poison validator present as unauthenticated");
        assert!(!poisoned.authenticated);
        assert!(poisoned.stake_table_key.is_none());
        assert_eq!(poisoned.stake, U256::from(10));
        assert!(AuthenticatedValidator::try_from(poisoned).is_err());
    }

    #[test]
    fn test_register_v3_zero_bls_key_unauthenticated_in_from_l1_events() {
        let valid_val = TestValidator::random();
        let poison_val = TestValidator::random();
        let poison_account = poison_val.account;

        let events = vec![
            StakeTableEvent::RegisterV3((&valid_val).into()),
            StakeTableEvent::RegisterV3(register_v3_with_bls(&poison_val, zero_g2())),
            StakeTableEvent::Delegate(Delegated {
                delegator: Address::random(),
                validator: poison_account,
                amount: U256::from(10),
            }),
        ];

        let (validators, _) = validators_from_l1_events(events.into_iter()).expect("must not fail");
        let valid = validators
            .get(&valid_val.account)
            .expect("valid validator present");
        assert!(valid.authenticated);

        let poisoned = validators
            .get(&poison_account)
            .expect("poison validator present as unauthenticated");
        assert!(!poisoned.authenticated);
        assert!(poisoned.stake_table_key.is_none());
        assert_eq!(poisoned.stake, U256::from(10));
        assert!(AuthenticatedValidator::try_from(poisoned).is_err());
    }

    /// Two distinct off-curve registrations must both succeed; unparsable
    /// keys are never inserted into `used_bls_keys`.
    #[test]
    fn test_two_distinct_unparsable_g2_keys_both_register() {
        let zero = zero_g2();
        // x=(1, 0), y=(0, 0): violates y² = x³ + b' over Fp2.
        let nonzero = G2PointSol {
            x0: U256::from(1),
            x1: U256::ZERO,
            y0: U256::ZERO,
            y1: U256::ZERO,
        };
        assert!(BLSPubKey::try_from(zero).is_err());
        assert!(BLSPubKey::try_from(nonzero).is_err());
        assert_ne!(zero, nonzero);

        let acc_a = Address::random();
        let acc_b = Address::random();

        let mut state = StakeTableState::default();
        state
            .apply_event(StakeTableEvent::RegisterV2(ValidatorRegisteredV2 {
                account: acc_a,
                blsVK: zero,
                schnorrVK: StateKeyPair::generate().ver_key().into(),
                commission: 0,
                blsSig: zero_g1().into(),
                schnorrSig: Bytes::default(),
                metadataUri: String::new(),
            }))
            .expect("first unparsable register must not fail")
            .expect("first unparsable register must apply");
        state
            .apply_event(StakeTableEvent::RegisterV2(ValidatorRegisteredV2 {
                account: acc_b,
                blsVK: nonzero,
                schnorrVK: StateKeyPair::generate().ver_key().into(),
                commission: 0,
                blsSig: zero_g1().into(),
                schnorrSig: Bytes::default(),
                metadataUri: String::new(),
            }))
            .expect("second unparsable register must not fail")
            .expect("second unparsable register must apply");

        for account in [acc_a, acc_b] {
            let v = state.validators().get(&account).expect("present");
            assert!(!v.authenticated);
            assert!(v.stake_table_key.is_none());
        }
        assert!(state.used_bls_keys().is_empty());
    }

    /// Two distinct V3 off-curve registrations must both succeed; unparsable
    /// keys are never inserted into `used_bls_keys`. Each account uses a
    /// distinct nonzero x25519 key so the x25519 dedup check does not fire.
    #[test]
    fn test_register_v3_two_distinct_unparsable_g2_keys_both_register() {
        let zero = zero_g2();
        // x=(1, 0), y=(0, 0): violates y² = x³ + b' over Fp2.
        let nonzero = G2PointSol {
            x0: U256::from(1),
            x1: U256::ZERO,
            y0: U256::ZERO,
            y1: U256::ZERO,
        };
        assert!(BLSPubKey::try_from(zero).is_err());
        assert!(BLSPubKey::try_from(nonzero).is_err());
        assert_ne!(zero, nonzero);

        let val_a = TestValidator::random();
        let val_b = TestValidator::random();
        let acc_a = val_a.account;
        let acc_b = val_b.account;

        let mut state = StakeTableState::default();
        state
            .apply_event(StakeTableEvent::RegisterV3(register_v3_with_bls(
                &val_a, zero,
            )))
            .expect("first unparsable register must not fail")
            .expect("first unparsable register must apply");
        state
            .apply_event(StakeTableEvent::RegisterV3(register_v3_with_bls(
                &val_b, nonzero,
            )))
            .expect("second unparsable register must not fail")
            .expect("second unparsable register must apply");

        for account in [acc_a, acc_b] {
            let v = state.validators().get(&account).expect("present");
            assert!(!v.authenticated);
            assert!(v.stake_table_key.is_none());
        }
        assert!(state.used_bls_keys().is_empty());
    }

    /// After a poison Register, a subsequent valid KeyUpdateV2 must
    /// authenticate the validator and install the new keys.
    #[test]
    fn test_zero_g2_then_valid_key_update() {
        let mut state = StakeTableState::default();
        let valid_val = TestValidator::random();
        let account = valid_val.account;

        state
            .apply_event(StakeTableEvent::RegisterV2(ValidatorRegisteredV2 {
                account,
                blsVK: zero_g2(),
                schnorrVK: StateKeyPair::generate().ver_key().into(),
                commission: 0,
                blsSig: zero_g1().into(),
                schnorrSig: Bytes::default(),
                metadataUri: String::new(),
            }))
            .unwrap()
            .unwrap();
        assert!(!state.validators().get(&account).unwrap().authenticated);

        let new_keys = TestValidator::random_update_keys(account, 0);
        let update: ConsensusKeysUpdatedV2 = (&new_keys).into();
        state
            .apply_event(StakeTableEvent::KeyUpdateV2(update))
            .unwrap()
            .unwrap();

        let v = state.validators().get(&account).unwrap();
        let expected_bls = BLSPubKey::try_from(new_keys.bls_vk).unwrap();
        assert_eq!(v.stake_table_key.as_ref(), Some(&expected_bls));
        // KeyUpdateV2 authenticates signatures, so on success the validator
        // is promoted to `authenticated=true`.
        assert!(v.authenticated);
    }

    #[test]
    fn test_register_v3_zero_g2_then_valid_key_update() {
        let val = TestValidator::random();
        let account = val.account;
        let mut state = StakeTableState::default();

        state
            .apply_event(StakeTableEvent::RegisterV3(register_v3_with_bls(
                &val,
                zero_g2(),
            )))
            .unwrap()
            .unwrap();
        assert!(!state.validators().get(&account).unwrap().authenticated);

        let new_keys = TestValidator::random_update_keys(account, 0);
        let update: ConsensusKeysUpdatedV2 = (&new_keys).into();
        state
            .apply_event(StakeTableEvent::KeyUpdateV2(update))
            .unwrap()
            .unwrap();

        let v = state.validators().get(&account).unwrap();
        let expected_bls = BLSPubKey::try_from(new_keys.bls_vk).unwrap();
        assert_eq!(v.stake_table_key.as_ref(), Some(&expected_bls));
        // KeyUpdateV2 authenticates signatures, so on success the validator
        // is promoted to `authenticated=true`.
        assert!(v.authenticated);
    }

    #[test]
    fn test_key_update_bad_key_no_corruption() {
        // V1 path
        let mut state_v1 = StakeTableState::default();
        let val = TestValidator::random();
        state_v1
            .apply_event(StakeTableEvent::Register((&val).into()))
            .unwrap()
            .unwrap();
        let prior_v1 = state_v1
            .validators()
            .get(&val.account)
            .unwrap()
            .stake_table_key;
        assert_matches!(
            state_v1.apply_event(StakeTableEvent::KeyUpdate(ConsensusKeysUpdated {
                account: val.account,
                blsVK: zero_g2(),
                schnorrVK: StateKeyPair::generate().ver_key().into(),
            })),
            Ok(Err(ExpectedStakeTableError::InvalidBlsKey))
        );
        assert_eq!(
            state_v1
                .validators()
                .get(&val.account)
                .unwrap()
                .stake_table_key,
            prior_v1
        );

        // V2 path: replay-from-persistence safety net; live fetch is pre-filtered.
        let mut state_v2 = StakeTableState::default();
        let val2 = TestValidator::random();
        state_v2
            .apply_event(StakeTableEvent::RegisterV2((&val2).into()))
            .unwrap()
            .unwrap();
        let prior_v2 = state_v2
            .validators()
            .get(&val2.account)
            .unwrap()
            .stake_table_key;
        assert_matches!(
            state_v2.apply_event(StakeTableEvent::KeyUpdateV2(ConsensusKeysUpdatedV2 {
                account: val2.account,
                blsVK: zero_g2(),
                schnorrVK: StateKeyPair::generate().ver_key().into(),
                blsSig: zero_g1().into(),
                schnorrSig: Bytes::default(),
            })),
            Ok(Err(ExpectedStakeTableError::InvalidBlsKey))
        );
        assert_eq!(
            state_v2
                .validators()
                .get(&val2.account)
                .unwrap()
                .stake_table_key,
            prior_v2
        );
    }
}

// Deploys StakeTableV3 on anvil and fuzzes the property: Solidity accepts an x25519 key =>
// `apply_event` returns the outer `Ok(_)` and stores `parse_x25519_key(key).ok()`.
// See `parse_x25519_key` for why contract-rejected keys must still soft-fail.
#[cfg(test)]
mod proptest_x25519_key {
    use alloy::{
        primitives::FixedBytes,
        providers::{ProviderBuilder, WalletProvider},
    };
    use hotshot_contract_adapter::sol_types::StakeTableV4;
    use proptest::{
        prelude::*,
        test_runner::{Config as ProptestConfig, TestRunner},
    };

    use super::{testing::TestValidator, *};

    fn x25519_key_strategy() -> impl Strategy<Value = [u8; 32]> {
        // LE encoding of the curve25519 field prime p = 2^255 - 19.
        let mut p = [0xffu8; 32];
        p[0] = 0xed;
        p[31] = 0x7f;
        prop_oneof![
            // Uniform random bytes
            any::<[u8; 32]>(),
            // All zeros (contract rejects)
            Just([0u8; 32]),
            // Exactly p: nonzero but non-canonical
            Just(p),
            // The 19 non-canonical encodings p..2^255-1 (0xed + 18 = 0xff, so no overflow)
            (0..19u8).prop_map(move |k| {
                let mut key = p;
                key[0] += k;
                key
            }),
            // p - 1: largest canonical value
            Just({
                let mut key = p;
                key[0] = 0xec;
                key
            }),
            // 2^256 - 1: top bit set. Rust parses it (bit 255 is only masked during DH),
            // the contract rejects it as a non-canonical alias.
            Just([0xffu8; 32]),
            // Top bit only: same alias class as above
            Just({
                let mut key = [0u8; 32];
                key[31] = 0x80;
                key
            }),
            // Small integers, including low-order point encodings
            (0..=2u8).prop_map(|v| {
                let mut key = [0u8; 32];
                key[0] = v;
                key
            }),
        ]
    }

    #[test]
    fn solidity_rust_x25519_validation_equivalence() {
        let rt = tokio::runtime::Runtime::new().unwrap();

        let provider = ProviderBuilder::new().connect_anvil_with_wallet();
        let sender = provider.default_signer_address();
        let contract_addr = rt.block_on(async {
            let contract = StakeTableV3::deploy(&provider).await.unwrap();
            *contract.address()
        });
        // The V4 bindings, whose types the test keys have; the calldata is the same as V3's.
        let contract = StakeTableV4::new(contract_addr, &provider);

        // Committed registration for the update-path oracle: gives `updateX25519Key` an
        // active validator. Done before both passes so every case sees identical state.
        let registered = TestValidator::random_update_keys(sender, 100).with_x25519_key([7u8; 32]);
        rt.block_on(async {
            let receipt = contract
                .registerValidatorV3(
                    registered.bls_vk,
                    registered.schnorr_vk,
                    registered.bls_sig.into(),
                    registered.schnorr_sig.clone(),
                    registered.commission,
                    String::new(),
                    FixedBytes(registered.x25519_key),
                    registered.p2p_addr.clone(),
                )
                .send()
                .await
                .unwrap()
                .get_receipt()
                .await
                .unwrap();
            assert!(receipt.status());
        });

        // Rust mirror of the committed registration, base state for the update pass.
        let mut registered_state = StakeTableState::default();
        registered_state
            .apply_event(StakeTableEvent::RegisterV3((&registered).into()))
            .unwrap()
            .unwrap();

        let base = TestValidator::random();

        let cases = std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(512);
        let mut runner = TestRunner::new(ProptestConfig {
            cases,
            ..ProptestConfig::default()
        });

        // Register path: static call so no state is committed between cases.
        runner
            .run(&x25519_key_strategy(), |key| {
                let sol_valid = rt.block_on(async {
                    contract
                        .registerValidatorV3(
                            base.bls_vk,
                            base.schnorr_vk,
                            base.bls_sig.into(),
                            base.schnorr_sig.clone(),
                            base.commission,
                            String::new(),
                            FixedBytes(key),
                            base.p2p_addr.clone(),
                        )
                        .from(base.account)
                        .call()
                        .await
                        .is_ok()
                });

                let val = base.clone().with_x25519_key(key);
                let mut state = StakeTableState::default();
                let result = state.apply_event(StakeTableEvent::RegisterV3((&val).into()));

                if sol_valid {
                    prop_assert!(
                        result.is_ok(),
                        "Solidity accepted registration with x25519 key {key:?} but apply_event \
                         failed: {result:?}"
                    );
                    let stored = state.validators().get(&val.account).unwrap().x25519_key;
                    // Contract-valid keys are always Rust-parsable, so `stored` must
                    // not degrade to `None`; the eq then pins the exact key.
                    prop_assert!(stored.is_some());
                    prop_assert_eq!(stored, parse_x25519_key(key).ok());
                }
                Ok(())
            })
            .unwrap();

        // Update path: static call against the committed registration.
        runner
            .run(&x25519_key_strategy(), |key| {
                let sol_valid = rt.block_on(async {
                    contract
                        .updateX25519Key(FixedBytes(key))
                        .from(sender)
                        .call()
                        .await
                        .is_ok()
                });

                let mut state = registered_state.clone();
                let result = state.apply_event(registered.x25519_update(key));

                if sol_valid {
                    prop_assert!(
                        result.is_ok(),
                        "Solidity accepted x25519 key update {key:?} but apply_event failed: \
                         {result:?}"
                    );
                    let stored = state.validators().get(&sender).unwrap().x25519_key;
                    prop_assert!(stored.is_some());
                    prop_assert_eq!(stored, parse_x25519_key(key).ok());
                }
                Ok(())
            })
            .unwrap();
    }
}

#[cfg(test)]
mod slh_dsa_proof_tests {
    use hotshot_types::slh_dsa;

    use super::*;

    /// The verifier failed before it reached a verdict.
    fn not_checked() -> StakeTableSolError {
        StakeTableSolError::SlhDsaInternal(slh_dsa::Error::PublicKeyMismatch)
    }

    fn invalid() -> StakeTableSolError {
        StakeTableSolError::InvalidSlhDsaSignature(slh_dsa::Error::InvalidSignature)
    }

    /// Reading it as an invalid proof would register the validator without its key on this node
    /// only, and the nodes would disagree on the stake table.
    #[test]
    fn test_registration_with_unchecked_slh_dsa_proof_is_fatal() {
        let state = StakeTableState::default();
        let account = Address::random();
        assert!(matches!(
            state.unused_slh_dsa_key(&account, Err(not_checked())),
            Err(StakeTableError::SlhDsaProofNotChecked(_))
        ));
        assert!(matches!(
            state.unused_slh_dsa_key(&account, Err(invalid())),
            Ok(None)
        ));
        let key = SlhDsaKeyBytes::from([1; 32]);
        assert!(matches!(state.unused_slh_dsa_key(&account, Ok(key)), Ok(Some(k)) if k == key));
    }

    /// Skipping the event would leave this node alone without the key.
    #[test]
    fn test_key_update_with_unchecked_slh_dsa_proof_is_fatal() {
        assert!(matches!(
            failed_key_update(Address::random(), not_checked()),
            Err(StakeTableError::SlhDsaProofNotChecked(_))
        ));
        assert!(matches!(
            failed_key_update(Address::random(), invalid()),
            Ok(ExpectedStakeTableError::InvalidKeyUpdateProof(_))
        ));
    }

    #[test]
    fn test_debug_of_v4_events_names_the_account() {
        let account = Address::repeat_byte(0x11);
        let events: [StakeTableEvent; 3] = [
            ValidatorRegisteredV4 {
                account,
                ..Default::default()
            }
            .into(),
            SlhDsaKeyUpdated {
                validator: account,
                ..Default::default()
            }
            .into(),
            ConsensusKeysUpdatedV4 {
                account,
                ..Default::default()
            }
            .into(),
        ];
        let debug = events.map(|event| format!("{event:?}"));
        assert_eq!(
            debug,
            [
                format!("RegisterV4({account:?})"),
                format!("SlhDsaKeyUpdate({account:?})"),
                format!("KeyUpdateV4({account:?})"),
            ]
        );
    }
}

/// StakeTableV4 logs through the fetch path: decoded, validated, sorted and replayed.
#[cfg(test)]
mod fetch_v4_tests {
    use alloy::primitives::{Bytes, LogData, keccak256};
    use hotshot_contract_adapter::sol_types::StakeTableV4 as V4;
    use hotshot_types::slh_dsa::SlhDsaPrivKey;
    use versions::{EPOCH_VERSION, SLH_DSA_VERSION};

    use super::{
        testing::{
            TestValidator, key_update_v4, register_v4, slh_dsa_key_bytes, slh_dsa_key_update,
            slh_dsa_proof,
        },
        *,
    };

    #[test]
    fn test_v4_logs_decode_in_l1_order_among_v3_logs() {
        let upgraded = TestValidator::random();
        let v4_only = TestValidator::random();
        let registration_v3 = ValidatorRegisteredV3::from(&upgraded);
        let registration_v4 = register_v4(&v4_only, &slh_dsa_key());
        let delegation = Delegated {
            delegator: Address::random(),
            validator: v4_only.account,
            amount: U256::from(1000),
        };
        let update = slh_dsa_key_update(upgraded.account, &slh_dsa_key());
        let rotation = key_update_v4(&v4_only.randomize_keys(), &slh_dsa_key());

        // One block, in another order than the contract emitted them.
        let logs = vec![
            log(&rotation, 7, 4),
            log(&delegation, 7, 2),
            log(&registration_v4, 7, 1),
            log(&update, 7, 3),
            log(&registration_v3, 7, 0),
        ];
        let events = sort_stake_table_events(Fetcher::decode_events(logs).unwrap()).unwrap();

        assert_eq!(
            events,
            vec![
                ((7, 0), StakeTableEvent::RegisterV3(registration_v3)),
                ((7, 1), StakeTableEvent::RegisterV4(registration_v4)),
                ((7, 2), StakeTableEvent::Delegate(delegation)),
                ((7, 3), StakeTableEvent::SlhDsaKeyUpdate(update)),
                ((7, 4), StakeTableEvent::KeyUpdateV4(rotation)),
            ]
        );
    }

    /// A store records the event set its scan covered, so the filter must not change without
    /// [`Fetcher::EVENT_SET_VERSION`]. To change the filter: raise the version, teach
    /// `rescan_skipped_events` which contract emits the new events, then update this list.
    #[test]
    fn test_event_set_version_pins_the_filter() {
        const EVENT_SET_2: [&str; 16] = [
            "ValidatorRegistered(address,(uint256,uint256,uint256,uint256),(uint256,uint256),\
             uint16)",
            "ValidatorRegisteredV2(address,(uint256,uint256,uint256,uint256),(uint256,uint256),\
             uint16,(uint256,uint256),bytes,string)",
            "ValidatorRegisteredV3(address,(uint256,uint256,uint256,uint256),(uint256,uint256),\
             uint16,(uint256,uint256),bytes,string,bytes32,string)",
            "ValidatorExit(address)",
            "ValidatorExitV2(address,uint256)",
            "Delegated(address,address,uint256)",
            "Undelegated(address,address,uint256)",
            "UndelegatedV2(address,address,uint64,uint256,uint256)",
            "ConsensusKeysUpdated(address,(uint256,uint256,uint256,uint256),(uint256,uint256))",
            "ConsensusKeysUpdatedV2(address,(uint256,uint256,uint256,uint256),(uint256,uint256),\
             (uint256,uint256),bytes)",
            "CommissionUpdated(address,uint256,uint16,uint16)",
            "X25519KeyUpdated(address,bytes32)",
            "P2pAddrUpdated(address,string)",
            "ValidatorRegisteredV4(address,(uint256,uint256),uint16,bytes,string,bytes32,string,\
             bytes32,bytes)",
            "SlhDsaKeyUpdated(address,bytes32,bytes)",
            "ConsensusKeysUpdatedV4(address,(uint256,uint256),bytes,bytes32,bytes)",
        ];
        let pinned: HashSet<_> = EVENT_SET_2.iter().map(keccak256).collect();

        let filter = Fetcher::events_filter(Address::ZERO, 0, 1);
        let asked: HashSet<_> = filter.topics[0].iter().copied().collect();

        assert_eq!((Fetcher::EVENT_SET_VERSION, asked), (2, pinned));
    }

    /// The fetch decodes every log with the V4 bindings, also the logs of a V1 to V3 contract.
    /// That holds while V4 emits the V1 to V3 events with the signatures of V3.
    #[test]
    fn test_v4_emits_the_v3_events_with_the_same_signatures() {
        use hotshot_contract_adapter::sol_types::StakeTableV3 as V3;

        let signatures = [
            (
                V3::ValidatorRegistered::SIGNATURE,
                V4::ValidatorRegistered::SIGNATURE,
            ),
            (
                V3::ValidatorRegisteredV2::SIGNATURE,
                V4::ValidatorRegisteredV2::SIGNATURE,
            ),
            (
                V3::ValidatorRegisteredV3::SIGNATURE,
                V4::ValidatorRegisteredV3::SIGNATURE,
            ),
            (V3::ValidatorExit::SIGNATURE, V4::ValidatorExit::SIGNATURE),
            (
                V3::ValidatorExitV2::SIGNATURE,
                V4::ValidatorExitV2::SIGNATURE,
            ),
            (V3::Delegated::SIGNATURE, V4::Delegated::SIGNATURE),
            (V3::Undelegated::SIGNATURE, V4::Undelegated::SIGNATURE),
            (V3::UndelegatedV2::SIGNATURE, V4::UndelegatedV2::SIGNATURE),
            (
                V3::ConsensusKeysUpdated::SIGNATURE,
                V4::ConsensusKeysUpdated::SIGNATURE,
            ),
            (
                V3::ConsensusKeysUpdatedV2::SIGNATURE,
                V4::ConsensusKeysUpdatedV2::SIGNATURE,
            ),
            (
                V3::CommissionUpdated::SIGNATURE,
                V4::CommissionUpdated::SIGNATURE,
            ),
            (
                V3::X25519KeyUpdated::SIGNATURE,
                V4::X25519KeyUpdated::SIGNATURE,
            ),
            (V3::P2pAddrUpdated::SIGNATURE, V4::P2pAddrUpdated::SIGNATURE),
        ];
        for (v3, v4) in signatures {
            assert_eq!(v3, v4);
        }

        let delegation = V3::Delegated {
            delegator: Address::random(),
            validator: Address::random(),
            amount: U256::from(1000),
        };
        let events = Fetcher::decode_events(vec![log(&delegation, 1, 0)]).unwrap();
        assert!(matches!(
            &events[..],
            [(StakeTableEvent::Delegate(d), _)] if d.validator == delegation.validator
        ));
    }

    /// Losing a V4 event would give this node another stake table than a node that read it, so
    /// the fetch stops. A V3 log that does not decode is dropped, as before.
    #[test]
    fn test_v4_log_that_does_not_decode_stops_the_fetch() {
        let without_data =
            |event: LogData| LogData::new_unchecked(event.topics().to_vec(), Bytes::new());
        let validator = TestValidator::random();
        let key = slh_dsa_key();
        let v4_logs = [
            register_v4(&validator, &key).encode_log_data(),
            slh_dsa_key_update(validator.account, &key).encode_log_data(),
            key_update_v4(&validator, &key).encode_log_data(),
        ];
        for data in v4_logs {
            let result = Fetcher::decode_events(vec![raw_log(without_data(data), 1, 0)]);
            assert!(
                matches!(result, Err(StakeTableError::StakeTableEventDecodeError(_))),
                "{result:?}"
            );
        }

        let v3_log = ValidatorRegisteredV3::from(&validator).encode_log_data();
        let events = Fetcher::decode_events(vec![raw_log(without_data(v3_log), 1, 0)]).unwrap();
        assert!(events.is_empty());
    }

    /// The fetch stores a StakeTableV4 event whatever its proofs, and `apply_event` decides. So
    /// every node stores the same events, and a proof this node could not check is checked again
    /// on the next replay.
    #[test]
    fn test_validate_event_keeps_v4_events_with_bad_proofs() {
        let validator = TestValidator::random();
        let key = slh_dsa_key();
        let proof_of_another_key = slh_dsa_proof(&slh_dsa_key(), validator.account);

        assert!(keeps(slh_dsa_key_update(validator.account, &key)));
        assert!(keeps(SlhDsaKeyUpdated {
            slhDsaSig: proof_of_another_key.clone(),
            ..slh_dsa_key_update(validator.account, &key)
        }));
        assert!(keeps(key_update_v4(&validator, &key)));
        assert!(keeps(ConsensusKeysUpdatedV4 {
            schnorrSig: TestValidator::random().schnorr_sig,
            slhDsaSig: proof_of_another_key.clone(),
            ..key_update_v4(&validator, &key)
        }));
        assert!(keeps(ValidatorRegisteredV4 {
            schnorrSig: TestValidator::random().schnorr_sig,
            slhDsaSig: proof_of_another_key,
            ..register_v4(&validator, &key)
        }));
    }

    /// The path of a validator registered before StakeTableV4: the key is on its record and in
    /// the stake table hash, and the validator is eligible from `SLH_DSA_VERSION` on.
    #[test]
    fn test_fetched_slh_dsa_key_update_sets_the_key_of_a_v3_validator() {
        let validator = TestValidator::random();
        let key = slh_dsa_key();
        let before = vec![
            log(&ValidatorRegisteredV3::from(&validator), 1, 0),
            log(&delegation_to(validator.account), 1, 1),
        ];
        let mut after = before.clone();
        after.push(log(&slh_dsa_key_update(validator.account, &key), 2, 0));

        let set_before = validator_set(before.clone(), EPOCH_VERSION).unwrap();
        let set_after = validator_set(after.clone(), EPOCH_VERSION).unwrap();

        assert_eq!(
            set_before.all_validators()[&validator.account].slh_dsa_key,
            None
        );
        assert_eq!(
            set_after.all_validators()[&validator.account].slh_dsa_key,
            Some(slh_dsa_key_bytes(&key))
        );
        assert_ne!(set_after.stake_table_hash(), set_before.stake_table_hash());
        assert!(
            set_after
                .active_validators()
                .contains_key(&validator.account)
        );

        assert!(validator_set(before, SLH_DSA_VERSION).is_err());
        let set_at_slh_dsa = validator_set(after, SLH_DSA_VERSION).unwrap();
        assert!(
            set_at_slh_dsa
                .active_validators()
                .contains_key(&validator.account)
        );
    }

    /// The registration registers the validator without the key. An update with a bad proof is
    /// stored and changes nothing. A valid update sets another key: the contract has marked the
    /// first one used.
    #[test]
    fn test_fetched_registration_with_a_bad_proof_recovers_with_a_key_update() {
        let validator = TestValidator::random();
        let key = slh_dsa_key();
        let registration = ValidatorRegisteredV4 {
            slhDsaSig: slh_dsa_proof(&slh_dsa_key(), validator.account),
            ..register_v4(&validator, &key)
        };
        let bad_update = SlhDsaKeyUpdated {
            slhDsaSig: slh_dsa_proof(&key, Address::random()),
            ..slh_dsa_key_update(validator.account, &slh_dsa_key())
        };
        let registered = vec![log(&registration, 1, 0)];
        let mut with_bad_update = registered.clone();
        with_bad_update.push(log(&bad_update, 2, 0));
        let another_key = slh_dsa_key();
        let mut recovered = with_bad_update.clone();
        recovered.push(log(
            &slh_dsa_key_update(validator.account, &another_key),
            3,
            0,
        ));

        let (validators, hash) = replayed(registered);
        assert_eq!(validators[&validator.account].slh_dsa_key, None);

        let (validators, hash_with_bad_update) = replayed(with_bad_update.clone());
        assert_eq!(validators[&validator.account].slh_dsa_key, None);
        assert_eq!(hash_with_bad_update, hash);
        assert_eq!(fetched(with_bad_update).len(), 2);

        let (validators, hash_recovered) = replayed(recovered);
        assert_eq!(
            validators[&validator.account].slh_dsa_key,
            Some(slh_dsa_key_bytes(&another_key))
        );
        assert_ne!(hash_recovered, hash);
    }

    /// A rotation with one bad proof is skipped whole, so neither key changes.
    #[test]
    fn test_fetched_key_update_v4_with_one_bad_proof_changes_neither_key() {
        let validator = TestValidator::random();
        let key = slh_dsa_key();
        let rotation = key_update_v4(&validator.randomize_keys(), &slh_dsa_key());
        let bad_slh_dsa_proof = ConsensusKeysUpdatedV4 {
            slhDsaSig: slh_dsa_proof(&key, validator.account),
            ..rotation.clone()
        };
        let bad_schnorr_proof = ConsensusKeysUpdatedV4 {
            schnorrSig: validator.schnorr_sig.clone(),
            ..rotation.clone()
        };
        let registered = vec![log(&register_v4(&validator, &key), 1, 0)];
        let (validators, hash) = replayed(registered.clone());
        let record = validators[&validator.account].clone();

        for bad_rotation in [bad_slh_dsa_proof, bad_schnorr_proof] {
            let mut logs = registered.clone();
            logs.push(log(&bad_rotation, 2, 0));
            let (validators, hash_after) = replayed(logs);
            assert_eq!(validators[&validator.account], record);
            assert_eq!(hash_after, hash);
        }

        let mut logs = registered;
        logs.push(log(&rotation, 2, 0));
        let (validators, hash_after) = replayed(logs);
        assert_eq!(
            validators[&validator.account].slh_dsa_key,
            Some(rotation.slhDsaVK.0.into())
        );
        assert_ne!(
            validators[&validator.account].state_ver_key,
            record.state_ver_key
        );
        assert_ne!(hash_after, hash);
    }

    /// A release that does not read StakeTableV4 events fails here with `ValidatorNotFound`.
    #[test]
    fn test_fetched_delegation_to_a_validator_without_bls_key_applies() {
        let validator = TestValidator::random();
        let v4_only = TestValidator::random();
        let logs = vec![
            log(&ValidatorRegisteredV3::from(&validator), 1, 0),
            log(&delegation_to(validator.account), 1, 1),
            log(&register_v4(&v4_only, &slh_dsa_key()), 2, 0),
            log(&delegation_to(v4_only.account), 2, 1),
        ];

        let set = validator_set(logs, EPOCH_VERSION).unwrap();

        let registered = &set.all_validators()[&v4_only.account];
        assert_eq!(registered.stake, U256::from(1000));
        assert_eq!(registered.stake_table_key, None);
        assert!(registered.authenticated);
        assert_eq!(
            set.active_validators().keys().collect::<Vec<_>>(),
            vec![&validator.account]
        );
    }

    fn slh_dsa_key() -> SlhDsaPrivKey {
        SlhDsaPrivKey::generate().unwrap()
    }

    fn delegation_to(validator: Address) -> Delegated {
        Delegated {
            delegator: Address::random(),
            validator,
            amount: U256::from(1000),
        }
    }

    /// The log of `event` at `index` in L1 block `block`.
    fn log(event: &impl SolEvent, block: u64, index: u64) -> Log {
        raw_log(event.encode_log_data(), block, index)
    }

    fn raw_log(data: LogData, block: u64, index: u64) -> Log {
        Log {
            inner: alloy::primitives::Log {
                address: Address::ZERO,
                data,
            },
            block_number: Some(block),
            log_index: Some(index),
            ..Default::default()
        }
    }

    /// Whether `validate_event` keeps `event`.
    fn keeps(event: impl Into<StakeTableEvent>) -> bool {
        Fetcher::validate_event(&event.into(), &Log::default()).unwrap()
    }

    /// The events the fetch makes of `logs`, in L1 order.
    fn fetched(logs: Vec<Log>) -> Vec<(EventKey, StakeTableEvent)> {
        sort_stake_table_events(Fetcher::decode_events(logs).unwrap()).unwrap()
    }

    /// The registered validators and the stake table hash after replaying `logs`.
    fn replayed(logs: Vec<Log>) -> (RegisteredValidatorMap, StakeTableHash) {
        validators_from_l1_events(fetched(logs).into_iter().map(|(_, event)| event)).unwrap()
    }

    fn validator_set(logs: Vec<Log>, version: Version) -> anyhow::Result<ValidatorSet> {
        validator_set_from_events(fetched(logs), version)
    }

    /// The V1 to V3 events read with their StakeTableV4 copies: converted, fetched and stored.
    mod v4_copies {
        use alloy::primitives::FixedBytes;
        use hotshot_contract_adapter::sol_types::{
            EdOnBN254PointSol, G2PointSol, StakeTableV3 as V3, stake_table_v3, stake_table_v4,
        };
        use serde::Serialize;

        use super::*;

        /// Each of the 16 stake table events of `StakeTableV4Events` converts to the
        /// `StakeTableEvent` variant that holds the same value.
        #[test]
        fn test_v4_stake_table_events_convert_to_the_variant_with_the_same_value() {
            let validator = TestValidator::random();
            let rotated = validator.randomize_keys();
            let key = slh_dsa_key();
            let register = ValidatorRegistered::from(&validator);
            let register_v2 = ValidatorRegisteredV2::from(&validator);
            let register_v3 = ValidatorRegisteredV3::from(&validator);
            let registration_v4 = register_v4(&validator, &key);
            let exit = ValidatorExit::from(&validator);
            let exit_v2 = exit_v2(validator.account);
            let delegation = delegation_to(validator.account);
            let undelegation = undelegation(validator.account);
            let undelegation_v2 = undelegation_v2(validator.account);
            let key_update = ConsensusKeysUpdated::from(&rotated);
            let key_update_v2 = ConsensusKeysUpdatedV2::from(&rotated);
            let rotation_v4 = key_update_v4(&rotated, &key);
            let commission = commission_update(validator.account);
            let x25519 = x25519_update(validator.account);
            let p2p = p2p_update(validator.account);
            let slh_dsa = slh_dsa_key_update(validator.account, &key);

            let cases = [
                (
                    StakeTableV4Events::ValidatorRegistered(register),
                    StakeTableEvent::Register(register),
                ),
                (
                    StakeTableV4Events::ValidatorRegisteredV2(register_v2.clone()),
                    StakeTableEvent::RegisterV2(register_v2),
                ),
                (
                    StakeTableV4Events::ValidatorExit(exit),
                    StakeTableEvent::Deregister(exit),
                ),
                (
                    StakeTableV4Events::ValidatorExitV2(exit_v2.clone()),
                    StakeTableEvent::DeregisterV2(exit_v2),
                ),
                (
                    StakeTableV4Events::Delegated(delegation),
                    StakeTableEvent::Delegate(delegation),
                ),
                (
                    StakeTableV4Events::Undelegated(undelegation),
                    StakeTableEvent::Undelegate(undelegation),
                ),
                (
                    StakeTableV4Events::UndelegatedV2(undelegation_v2.clone()),
                    StakeTableEvent::UndelegateV2(undelegation_v2),
                ),
                (
                    StakeTableV4Events::ConsensusKeysUpdated(key_update),
                    StakeTableEvent::KeyUpdate(key_update),
                ),
                (
                    StakeTableV4Events::ConsensusKeysUpdatedV2(key_update_v2.clone()),
                    StakeTableEvent::KeyUpdateV2(key_update_v2),
                ),
                (
                    StakeTableV4Events::CommissionUpdated(commission.clone()),
                    StakeTableEvent::CommissionUpdate(commission),
                ),
                (
                    StakeTableV4Events::ValidatorRegisteredV3(register_v3.clone()),
                    StakeTableEvent::RegisterV3(register_v3),
                ),
                (
                    StakeTableV4Events::X25519KeyUpdated(x25519.clone()),
                    StakeTableEvent::X25519KeyUpdate(x25519),
                ),
                (
                    StakeTableV4Events::P2pAddrUpdated(p2p.clone()),
                    StakeTableEvent::P2pAddrUpdate(p2p),
                ),
                (
                    StakeTableV4Events::ValidatorRegisteredV4(registration_v4.clone()),
                    StakeTableEvent::RegisterV4(registration_v4),
                ),
                (
                    StakeTableV4Events::SlhDsaKeyUpdated(slh_dsa.clone()),
                    StakeTableEvent::SlhDsaKeyUpdate(slh_dsa),
                ),
                (
                    StakeTableV4Events::ConsensusKeysUpdatedV4(rotation_v4.clone()),
                    StakeTableEvent::KeyUpdateV4(rotation_v4),
                ),
            ];
            for (event, expected) in cases {
                assert_eq!(StakeTableEvent::try_from(event).unwrap(), expected);
            }
        }

        /// The 16 other events of `StakeTableV4Events` do not convert.
        #[test]
        fn test_other_v4_events_do_not_convert() {
            let account = Address::random();
            let validator = Address::random();
            let role = FixedBytes([1u8; 32]);
            let amount = U256::from(1000);
            let others = [
                StakeTableV4Events::ExitEscrowPeriodUpdated(V4::ExitEscrowPeriodUpdated {
                    newExitEscrowPeriod: 86_400,
                }),
                StakeTableV4Events::Initialized(V4::Initialized { version: 4 }),
                StakeTableV4Events::MaxCommissionIncreaseUpdated(
                    V4::MaxCommissionIncreaseUpdated {
                        newMaxIncrease: 500,
                    },
                ),
                StakeTableV4Events::MetadataUriUpdated(V4::MetadataUriUpdated {
                    validator,
                    metadataUri: "https://example.com/meta".to_string(),
                }),
                StakeTableV4Events::MinCommissionUpdateIntervalUpdated(
                    V4::MinCommissionUpdateIntervalUpdated {
                        newInterval: U256::from(86_400),
                    },
                ),
                StakeTableV4Events::MinDelegateAmountUpdated(V4::MinDelegateAmountUpdated {
                    newMinDelegateAmount: amount,
                }),
                StakeTableV4Events::OwnershipTransferred(V4::OwnershipTransferred {
                    previousOwner: account,
                    newOwner: Address::random(),
                }),
                StakeTableV4Events::Paused(V4::Paused { account }),
                StakeTableV4Events::RoleAdminChanged(V4::RoleAdminChanged {
                    role,
                    previousAdminRole: FixedBytes([2u8; 32]),
                    newAdminRole: FixedBytes([3u8; 32]),
                }),
                StakeTableV4Events::RoleGranted(V4::RoleGranted {
                    role,
                    account,
                    sender: Address::random(),
                }),
                StakeTableV4Events::RoleRevoked(V4::RoleRevoked {
                    role,
                    account,
                    sender: Address::random(),
                }),
                StakeTableV4Events::Unpaused(V4::Unpaused { account }),
                StakeTableV4Events::Upgraded(V4::Upgraded {
                    implementation: Address::random(),
                }),
                StakeTableV4Events::ValidatorExitClaimed(V4::ValidatorExitClaimed {
                    delegator: account,
                    validator,
                    amount,
                }),
                StakeTableV4Events::Withdrawal(V4::Withdrawal { account, amount }),
                StakeTableV4Events::WithdrawalClaimed(V4::WithdrawalClaimed {
                    delegator: account,
                    validator,
                    undelegationId: 1,
                    amount,
                }),
            ];
            for event in others {
                let debug = format!("{event:?}");
                assert!(StakeTableEvent::try_from(event).is_err(), "{debug}");
            }
        }

        /// The logs of all 13 V1 to V3 events, encoded with the StakeTableV3 copies, decode to
        /// the events that hold the StakeTableV4 copies with the same fields. A key update with a
        /// bad proof is dropped.
        #[test]
        fn test_v3_logs_decode_to_the_v4_copies() {
            let validator = TestValidator::random();
            let rotated = validator.randomize_keys();
            let register = ValidatorRegistered::from(&validator);
            let register_v2 = ValidatorRegisteredV2::from(&validator);
            let register_v3 = ValidatorRegisteredV3::from(&validator);
            let exit = ValidatorExit::from(&validator);
            let exit_v2 = exit_v2(validator.account);
            let delegation = delegation_to(validator.account);
            let undelegation = undelegation(validator.account);
            let undelegation_v2 = undelegation_v2(validator.account);
            let key_update = ConsensusKeysUpdated::from(&rotated);
            let key_update_v2 = ConsensusKeysUpdatedV2::from(&rotated);
            let commission = commission_update(validator.account);
            let x25519 = x25519_update(validator.account);
            let p2p = p2p_update(validator.account);

            let cases = [
                (
                    v3_register(&register).encode_log_data(),
                    StakeTableEvent::Register(register),
                ),
                (
                    v3_register_v2(&register_v2).encode_log_data(),
                    StakeTableEvent::RegisterV2(register_v2),
                ),
                (
                    v3_register_v3(&register_v3).encode_log_data(),
                    StakeTableEvent::RegisterV3(register_v3),
                ),
                (
                    v3_exit(&exit).encode_log_data(),
                    StakeTableEvent::Deregister(exit),
                ),
                (
                    v3_exit_v2(&exit_v2).encode_log_data(),
                    StakeTableEvent::DeregisterV2(exit_v2),
                ),
                (
                    v3_delegation(&delegation).encode_log_data(),
                    StakeTableEvent::Delegate(delegation),
                ),
                (
                    v3_undelegation(&undelegation).encode_log_data(),
                    StakeTableEvent::Undelegate(undelegation),
                ),
                (
                    v3_undelegation_v2(&undelegation_v2).encode_log_data(),
                    StakeTableEvent::UndelegateV2(undelegation_v2),
                ),
                (
                    v3_key_update(&key_update).encode_log_data(),
                    StakeTableEvent::KeyUpdate(key_update),
                ),
                (
                    v3_key_update_v2(&key_update_v2).encode_log_data(),
                    StakeTableEvent::KeyUpdateV2(key_update_v2),
                ),
                (
                    v3_commission_update(&commission).encode_log_data(),
                    StakeTableEvent::CommissionUpdate(commission),
                ),
                (
                    v3_x25519_update(&x25519).encode_log_data(),
                    StakeTableEvent::X25519KeyUpdate(x25519),
                ),
                (
                    v3_p2p_update(&p2p).encode_log_data(),
                    StakeTableEvent::P2pAddrUpdate(p2p),
                ),
            ];
            for (index, (data, expected)) in cases.into_iter().enumerate() {
                let decoded = Fetcher::decode_events(vec![raw_log(data, 1, index as u64)]).unwrap();
                let events: Vec<_> = decoded.into_iter().map(|(event, _)| event).collect();
                assert_eq!(events, vec![expected]);
            }

            let bad_key_update = ConsensusKeysUpdatedV2 {
                schnorrSig: validator.schnorr_sig.clone(),
                ..ConsensusKeysUpdatedV2::from(&rotated)
            };
            let bad_log = v3_key_update_v2(&bad_key_update).encode_log_data();
            let decoded = Fetcher::decode_events(vec![raw_log(bad_log, 2, 0)]).unwrap();
            assert!(decoded.is_empty());
        }

        /// A stored event that held a StakeTableV3 copy reads as the event that holds the V4 copy
        /// with the same fields, and writes the same JSON back. Both copies have the same bincode
        /// bytes.
        #[test]
        fn test_stored_events_of_the_v3_copies_read_as_the_v4_copies() {
            let validator = TestValidator::random();
            let register_v2 = ValidatorRegisteredV2::from(&validator);
            let register_v3 = ValidatorRegisteredV3::from(&validator);
            let key_update_v2 = ConsensusKeysUpdatedV2::from(&validator.randomize_keys());
            let delegation = delegation_to(validator.account);

            assert_same_stored_form(
                "RegisterV2",
                &v3_register_v2(&register_v2),
                &register_v2,
                StakeTableEvent::RegisterV2(register_v2.clone()),
            );
            assert_same_stored_form(
                "RegisterV3",
                &v3_register_v3(&register_v3),
                &register_v3,
                StakeTableEvent::RegisterV3(register_v3.clone()),
            );
            assert_same_stored_form(
                "KeyUpdateV2",
                &v3_key_update_v2(&key_update_v2),
                &key_update_v2,
                StakeTableEvent::KeyUpdateV2(key_update_v2.clone()),
            );
            assert_same_stored_form(
                "Delegate",
                &v3_delegation(&delegation),
                &delegation,
                StakeTableEvent::Delegate(delegation),
            );
        }

        /// `v3` stored as the `variant` of `StakeTableEvent` reads as `event` and writes back the
        /// same JSON, and `v3` and `v4` have the same bincode bytes.
        #[track_caller]
        fn assert_same_stored_form(
            variant: &str,
            v3: &impl Serialize,
            v4: &impl Serialize,
            event: StakeTableEvent,
        ) {
            let stored = serde_json::json!({ variant: v3 });
            let read: StakeTableEvent = serde_json::from_value(stored.clone()).unwrap();
            assert_eq!(read, event, "{variant}");
            assert_eq!(serde_json::to_value(&read).unwrap(), stored, "{variant}");
            assert_eq!(
                bincode::serialize(v3).unwrap(),
                bincode::serialize(v4).unwrap(),
                "{variant}"
            );
        }

        fn exit_v2(validator: Address) -> ValidatorExitV2 {
            ValidatorExitV2 {
                validator,
                unlocksAt: U256::from(1_700_000_000u64),
            }
        }

        fn undelegation(validator: Address) -> Undelegated {
            Undelegated {
                delegator: Address::random(),
                validator,
                amount: U256::from(400),
            }
        }

        fn undelegation_v2(validator: Address) -> UndelegatedV2 {
            UndelegatedV2 {
                delegator: Address::random(),
                validator,
                undelegationId: 7,
                amount: U256::from(300),
                unlocksAt: U256::from(1_700_000_000u64),
            }
        }

        fn commission_update(validator: Address) -> CommissionUpdated {
            CommissionUpdated {
                validator,
                timestamp: U256::from(1_700_000_000u64),
                oldCommission: 100,
                newCommission: 250,
            }
        }

        fn x25519_update(validator: Address) -> X25519KeyUpdated {
            X25519KeyUpdated {
                validator,
                x25519Key: FixedBytes([7u8; 32]),
            }
        }

        fn p2p_update(validator: Address) -> P2pAddrUpdated {
            P2pAddrUpdated {
                validator,
                p2pAddr: "example.com:9000".to_string(),
            }
        }

        // The StakeTableV3 copy of each StakeTableV4 event, field by field.

        fn v3_register(e: &ValidatorRegistered) -> V3::ValidatorRegistered {
            V3::ValidatorRegistered {
                account: e.account,
                blsVk: v3_g2(e.blsVk),
                schnorrVk: v3_ed(e.schnorrVk),
                commission: e.commission,
            }
        }

        fn v3_register_v2(e: &ValidatorRegisteredV2) -> V3::ValidatorRegisteredV2 {
            V3::ValidatorRegisteredV2 {
                account: e.account,
                blsVK: v3_g2(e.blsVK),
                schnorrVK: v3_ed(e.schnorrVK),
                commission: e.commission,
                blsSig: v3_g1(e.blsSig),
                schnorrSig: e.schnorrSig.clone(),
                metadataUri: e.metadataUri.clone(),
            }
        }

        fn v3_register_v3(e: &ValidatorRegisteredV3) -> V3::ValidatorRegisteredV3 {
            V3::ValidatorRegisteredV3 {
                account: e.account,
                blsVK: v3_g2(e.blsVK),
                schnorrVK: v3_ed(e.schnorrVK),
                commission: e.commission,
                blsSig: v3_g1(e.blsSig),
                schnorrSig: e.schnorrSig.clone(),
                metadataUri: e.metadataUri.clone(),
                x25519Key: e.x25519Key,
                p2pAddr: e.p2pAddr.clone(),
            }
        }

        fn v3_exit(e: &ValidatorExit) -> V3::ValidatorExit {
            V3::ValidatorExit {
                validator: e.validator,
            }
        }

        fn v3_exit_v2(e: &ValidatorExitV2) -> V3::ValidatorExitV2 {
            V3::ValidatorExitV2 {
                validator: e.validator,
                unlocksAt: e.unlocksAt,
            }
        }

        fn v3_delegation(e: &Delegated) -> V3::Delegated {
            V3::Delegated {
                delegator: e.delegator,
                validator: e.validator,
                amount: e.amount,
            }
        }

        fn v3_undelegation(e: &Undelegated) -> V3::Undelegated {
            V3::Undelegated {
                delegator: e.delegator,
                validator: e.validator,
                amount: e.amount,
            }
        }

        fn v3_undelegation_v2(e: &UndelegatedV2) -> V3::UndelegatedV2 {
            V3::UndelegatedV2 {
                delegator: e.delegator,
                validator: e.validator,
                undelegationId: e.undelegationId,
                amount: e.amount,
                unlocksAt: e.unlocksAt,
            }
        }

        fn v3_key_update(e: &ConsensusKeysUpdated) -> V3::ConsensusKeysUpdated {
            V3::ConsensusKeysUpdated {
                account: e.account,
                blsVK: v3_g2(e.blsVK),
                schnorrVK: v3_ed(e.schnorrVK),
            }
        }

        fn v3_key_update_v2(e: &ConsensusKeysUpdatedV2) -> V3::ConsensusKeysUpdatedV2 {
            V3::ConsensusKeysUpdatedV2 {
                account: e.account,
                blsVK: v3_g2(e.blsVK),
                schnorrVK: v3_ed(e.schnorrVK),
                blsSig: v3_g1(e.blsSig),
                schnorrSig: e.schnorrSig.clone(),
            }
        }

        fn v3_commission_update(e: &CommissionUpdated) -> V3::CommissionUpdated {
            V3::CommissionUpdated {
                validator: e.validator,
                timestamp: e.timestamp,
                oldCommission: e.oldCommission,
                newCommission: e.newCommission,
            }
        }

        fn v3_x25519_update(e: &X25519KeyUpdated) -> V3::X25519KeyUpdated {
            V3::X25519KeyUpdated {
                validator: e.validator,
                x25519Key: e.x25519Key,
            }
        }

        fn v3_p2p_update(e: &P2pAddrUpdated) -> V3::P2pAddrUpdated {
            V3::P2pAddrUpdated {
                validator: e.validator,
                p2pAddr: e.p2pAddr.clone(),
            }
        }

        fn v3_g2(point: G2PointSol) -> stake_table_v3::BN254::G2Point {
            stake_table_v3::BN254::G2Point {
                x0: point.x0,
                x1: point.x1,
                y0: point.y0,
                y1: point.y1,
            }
        }

        fn v3_g1(point: stake_table_v4::BN254::G1Point) -> stake_table_v3::BN254::G1Point {
            stake_table_v3::BN254::G1Point {
                x: point.x,
                y: point.y,
            }
        }

        fn v3_ed(point: EdOnBN254PointSol) -> stake_table_v3::EdOnBN254::EdOnBN254Point {
            stake_table_v3::EdOnBN254::EdOnBN254Point {
                x: point.x,
                y: point.y,
            }
        }
    }
}

#[cfg(all(test, feature = "rlp"))]
mod rlp_tests {
    use alloy_rlp::{Decodable, Encodable};
    use hotshot_types::{signature_key::BLSPubKey, traits::signature_key::StateSignatureKey};

    use super::*;

    #[test]
    fn test_registered_validator_round_canonical_order() {
        let seed = [0; 32];
        let validator1 = RegisteredValidator {
            account: Address::random(),
            stake_table_key: Some(BLSPubKey::generated_from_seed_indexed(seed, 0).0),
            state_ver_key: Some(SchnorrPubKey::generated_from_seed_indexed(seed, 0).0),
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
        };
        let validator2 = RegisteredValidator {
            account: Address::random(),
            ..validator1.clone()
        };

        // Two hashsets with different capacities are very likely to end up with a different
        // iteration order.
        let mut validator_exits1 = HashSet::with_capacity(100);
        let mut validator_exits2 = HashSet::with_capacity(10_000);
        let mut used_bls_keys1 = HashSet::with_capacity(100);
        let mut used_bls_keys2 = HashSet::with_capacity(10_000);
        let mut used_schnorr_keys1 = HashSet::with_capacity(100);
        let mut used_schnorr_keys2 = HashSet::with_capacity(10_000);
        let mut used_x25519_keys1 = HashSet::with_capacity(100);
        let mut used_x25519_keys2 = HashSet::with_capacity(10_000);

        for i in 0..100 {
            let exit = Address::random();
            let bls_key = BLSPubKey::generated_from_seed_indexed([0; 32], i).0;
            let schnorr_key = SchnorrPubKey::generated_from_seed_indexed([0; 32], i).0;
            let x25519_key = x25519::Keypair::generate().unwrap().public_key();

            validator_exits1.insert(exit);
            validator_exits2.insert(exit);
            used_bls_keys1.insert(bls_key);
            used_bls_keys2.insert(bls_key);
            used_schnorr_keys1.insert(schnorr_key.clone());
            used_schnorr_keys2.insert(schnorr_key);
            used_x25519_keys1.insert(x25519_key);
            used_x25519_keys2.insert(x25519_key);
        }
        assert_eq!(validator_exits1, validator_exits2);
        assert_eq!(used_bls_keys1, used_bls_keys2);
        assert_eq!(used_schnorr_keys1, used_schnorr_keys2);
        assert_eq!(used_x25519_keys1, used_x25519_keys2);
        assert_ne!(
            validator_exits1.iter().collect::<Vec<_>>(),
            validator_exits2.iter().collect::<Vec<_>>()
        );
        assert_ne!(
            used_bls_keys1.iter().collect::<Vec<_>>(),
            used_bls_keys2.iter().collect::<Vec<_>>()
        );
        assert_ne!(
            used_schnorr_keys1.iter().collect::<Vec<_>>(),
            used_schnorr_keys2.iter().collect::<Vec<_>>()
        );
        assert_ne!(
            used_x25519_keys1.iter().collect::<Vec<_>>(),
            used_x25519_keys2.iter().collect::<Vec<_>>()
        );

        let state1 = StakeTableState {
            validators: [
                (validator1.account, validator1.clone()),
                (validator2.account, validator2.clone()),
            ]
            .into_iter()
            .collect(),
            validator_exits: validator_exits1,
            used_bls_keys: used_bls_keys1,
            used_schnorr_keys: used_schnorr_keys1,
            used_x25519_keys: used_x25519_keys1,
            used_slh_dsa_keys: HashSet::new(),
        };
        let state2 = StakeTableState {
            validators: [
                (validator2.account, validator2.clone()),
                (validator1.account, validator1.clone()),
            ]
            .into_iter()
            .collect(),
            validator_exits: validator_exits2,
            used_bls_keys: used_bls_keys2,
            used_schnorr_keys: used_schnorr_keys2,
            used_x25519_keys: used_x25519_keys2,
            used_slh_dsa_keys: HashSet::new(),
        };
        assert_eq!(state1, state2);
        assert_eq!(state1.commit(), state2.commit());

        let mut bytes1 = vec![];
        state1.encode(&mut bytes1);
        assert_eq!(bytes1.len(), state1.length());

        let mut bytes2 = vec![];
        state2.encode(&mut bytes2);
        assert_eq!(bytes2.len(), state2.length());

        assert_eq!(bytes1, bytes2);
        assert_eq!(
            state1,
            StakeTableState::decode(&mut bytes2.as_slice()).unwrap()
        );
        assert_eq!(
            state2,
            StakeTableState::decode(&mut bytes1.as_slice()).unwrap()
        );
    }
}
