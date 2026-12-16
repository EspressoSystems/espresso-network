//! How the store encodes the values it keeps: the format byte of the value's type, then a message
//! of `membership.proto`, or JSON for the registered validators, the events and the checkpoint.

use alloy::primitives::U256;
use anyhow::{Context, bail, ensure};
use bytes::Bytes;
use espresso_types::{
    Header, RegisteredValidatorMap,
    traits::StakeTuple,
    v0_3::{RewardAmount, StakeTableEvent},
};
use hotshot_types::{
    drb::{DrbInput, DrbResult},
    traits::signature_key::SchemeId,
};
use prost::Message;
use serde::{Serialize, de::DeserializeOwned};

use super::Checkpoint;

mod proto {
    include!(concat!(env!("OUT_DIR"), "/espresso.membership.v1.rs"));
}

/// `value` as stored: [`Stored::FORMAT`], then its encoding.
pub(crate) fn encode<V: Stored>(value: &V) -> anyhow::Result<Bytes> {
    let mut bytes = vec![V::FORMAT];
    value.encode_into(&mut bytes)?;
    Ok(bytes.into())
}

/// The value `bytes` encodes, of the format its first byte names.
pub(crate) fn decode<V: Stored>(bytes: &[u8]) -> anyhow::Result<V> {
    match bytes.split_first() {
        Some((&format, rest)) if format == V::FORMAT => V::decode_from(rest),
        Some((&format, rest)) => V::decode_format(format, rest),
        None => bail!("an empty value"),
    }
}

/// A value the store keeps, as it encodes it after the format byte.
pub(crate) trait Stored: Sized {
    /// The format this version writes, the first byte of the type's values.
    ///
    /// It changes only for a change that readers of the current format cannot read; added fields
    /// and added types are not such changes. A JSON value's format changes when a field it needs
    /// is added, since earlier values lack it. A release that adds a format reads it in
    /// [`Stored::decode_format`] and keeps writing the current one; a later release writes the
    /// new one. So every binary that shares the store with one a release apart reads what the
    /// other writes, and a type's change leaves the values of the other types as they are.
    const FORMAT: u8 = 1;

    fn encode_into(&self, bytes: &mut Vec<u8>) -> anyhow::Result<()>;

    fn decode_from(bytes: &[u8]) -> anyhow::Result<Self>;

    /// The value of `format`, a format other than [`Stored::FORMAT`], that `bytes` hold after the
    /// format byte.
    fn decode_format(format: u8, _bytes: &[u8]) -> anyhow::Result<Self> {
        bail!(
            "a value of format {format}, this store reads {}",
            Self::FORMAT
        )
    }
}

impl Stored for StakeTuple {
    fn encode_into(&self, bytes: &mut Vec<u8>) -> anyhow::Result<()> {
        let (validators, reward, hash, scheme) = self;
        let scheme = match scheme {
            SchemeId::Bls => proto::Scheme::Bls,
            SchemeId::SlhDsa => proto::Scheme::SlhDsa,
        };
        let hash = hash
            .as_ref()
            .map(|hash| {
                anyhow::Ok(proto::StakeTableHash {
                    hash: Some(proto::stake_table_hash::Hash::StakeTableHash(bincoded(
                        hash,
                    )?)),
                })
            })
            .transpose()?;
        proto::Stake {
            validators: Some(proto::stake::Validators::AuthenticatedValidatorMap(
                bincoded(validators)?,
            )),
            block_reward: reward.map(|reward| reward.0.to_be_bytes::<32>().to_vec().into()),
            hash,
            scheme: scheme.into(),
        }
        .encode(bytes)?;
        Ok(())
    }

    fn decode_from(bytes: &[u8]) -> anyhow::Result<Self> {
        let stake = proto::Stake::decode(bytes)?;
        let validators = match stake.validators {
            Some(proto::stake::Validators::AuthenticatedValidatorMap(bytes)) => unbincoded(&bytes)?,
            None => bail!("validators of no type this store knows"),
        };
        let reward = stake
            .block_reward
            .map(|bytes| {
                ensure!(bytes.len() == 32, "a block reward not of 32 bytes");
                Ok(RewardAmount(U256::from_be_slice(&bytes)))
            })
            .transpose()?;
        let hash = stake
            .hash
            .map(|hash| match hash.hash {
                Some(proto::stake_table_hash::Hash::StakeTableHash(bytes)) => unbincoded(&bytes),
                None => bail!("a stake table hash of no type this store knows"),
            })
            .transpose()?;
        let scheme = match proto::Scheme::try_from(stake.scheme) {
            Ok(proto::Scheme::Bls) => SchemeId::Bls,
            Ok(proto::Scheme::SlhDsa) => SchemeId::SlhDsa,
            Err(_) => bail!("a key scheme this store does not know"),
        };
        Ok((validators, reward, hash, scheme))
    }
}

/// JSON, as `espresso-node` keeps them.
impl Stored for RegisteredValidatorMap {
    fn encode_into(&self, bytes: &mut Vec<u8>) -> anyhow::Result<()> {
        Ok(serde_json::to_writer(bytes, self)?)
    }

    fn decode_from(bytes: &[u8]) -> anyhow::Result<Self> {
        Ok(serde_json::from_slice(bytes)?)
    }
}

/// JSON, as `espresso-node` keeps them.
impl Stored for StakeTableEvent {
    fn encode_into(&self, bytes: &mut Vec<u8>) -> anyhow::Result<()> {
        Ok(serde_json::to_writer(bytes, self)?)
    }

    fn decode_from(bytes: &[u8]) -> anyhow::Result<Self> {
        Ok(serde_json::from_slice(bytes)?)
    }
}

/// JSON, as `espresso-node` keeps it.
impl Stored for Checkpoint {
    fn encode_into(&self, bytes: &mut Vec<u8>) -> anyhow::Result<()> {
        Ok(serde_json::to_writer(bytes, self)?)
    }

    fn decode_from(bytes: &[u8]) -> anyhow::Result<Self> {
        Ok(serde_json::from_slice(bytes)?)
    }
}

impl Stored for DrbResult {
    fn encode_into(&self, bytes: &mut Vec<u8>) -> anyhow::Result<()> {
        proto::DrbResult {
            drb_result: self.to_vec().into(),
        }
        .encode(bytes)?;
        Ok(())
    }

    fn decode_from(bytes: &[u8]) -> anyhow::Result<Self> {
        let result = proto::DrbResult::decode(bytes)?;
        result.drb_result[..]
            .try_into()
            .context("a DRB result not of 32 bytes")
    }
}

impl Stored for DrbInput {
    fn encode_into(&self, bytes: &mut Vec<u8>) -> anyhow::Result<()> {
        proto::DrbInput {
            input: Some(proto::drb_input::Input::DrbInput(bincoded(self)?)),
        }
        .encode(bytes)?;
        Ok(())
    }

    fn decode_from(bytes: &[u8]) -> anyhow::Result<Self> {
        match proto::DrbInput::decode(bytes)?.input {
            Some(proto::drb_input::Input::DrbInput(bytes)) => unbincoded(&bytes),
            None => bail!("DRB progress of no type this store knows"),
        }
    }
}

impl Stored for Header {
    fn encode_into(&self, bytes: &mut Vec<u8>) -> anyhow::Result<()> {
        proto::EpochRoot {
            root: Some(proto::epoch_root::Root::Header(bincoded(self)?)),
        }
        .encode(bytes)?;
        Ok(())
    }

    fn decode_from(bytes: &[u8]) -> anyhow::Result<Self> {
        match proto::EpochRoot::decode(bytes)?.root {
            Some(proto::epoch_root::Root::Header(bytes)) => unbincoded(&bytes),
            None => bail!("an epoch root of no type this store knows"),
        }
    }
}

/// `value` bincode-encoded, as consensus nodes exchange it.
fn bincoded<T: Serialize>(value: &T) -> anyhow::Result<Bytes> {
    Ok(bincode::serialize(value)?.into())
}

/// The value `bytes` bincode-encodes.
fn unbincoded<T: DeserializeOwned>(bytes: &[u8]) -> anyhow::Result<T> {
    Ok(bincode::deserialize(bytes)?)
}

#[cfg(test)]
mod tests {
    use espresso_types::StakeTableHash;

    use super::*;

    #[test]
    fn reads_a_stake_table_with_fields_it_does_not_know() {
        let stake: StakeTuple = (
            Default::default(),
            Some(RewardAmount(U256::from(7))),
            Some(StakeTableHash::from_raw([3; 32])),
            SchemeId::SlhDsa,
        );
        let mut bytes = Vec::new();
        stake.encode_into(&mut bytes).unwrap();
        // A field a later version added.
        prost::encoding::uint64::encode(99, &5, &mut bytes);
        assert_eq!(StakeTuple::decode_from(&bytes).unwrap(), stake);
    }

    #[test]
    fn refuses_a_stake_table_hash_of_an_unknown_type() {
        let mut bytes = Vec::new();
        proto::Stake {
            validators: Some(proto::stake::Validators::AuthenticatedValidatorMap(
                bincoded(&espresso_types::AuthenticatedValidatorMap::default()).unwrap(),
            )),
            // A hash in a field this store does not know, as a later hash type is.
            hash: Some(proto::StakeTableHash { hash: None }),
            ..Default::default()
        }
        .encode(&mut bytes)
        .unwrap();
        let err = StakeTuple::decode_from(&bytes).unwrap_err();
        assert!(
            err.to_string().contains("no type this store knows"),
            "{err:#}"
        );
    }
}
