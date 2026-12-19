//! State-changing operations for staking.
//!
//! The [`Transaction`] enum provides a single dispatch point for all state-changing operations.
//! Each variant uses the same [`Transaction::calldata`] method for both execute and export modes,
//! ensuring identical calldata generation.

use alloy::{
    network::Ethereum,
    primitives::{Address, Bytes, FixedBytes, U256},
    providers::{PendingTransactionBuilder, Provider},
    rpc::types::{TransactionInput, TransactionRequest},
    sol_types::SolCall,
};
use anyhow::{Context, Result, bail};
use espresso_safe_tx_builder::FunctionInfo;
use hotshot_contract_adapter::{
    evm::DecodeRevert,
    sol_types::{
        EdOnBN254PointSol,
        EspToken::{EspTokenErrors, approveCall, transferCall},
        G1PointSol,
        RewardClaim::{RewardClaimErrors, claimRewardsCall},
        StakeTableV3::{
            StakeTableV3Errors, claimValidatorExitCall, claimWithdrawalCall, delegateCall,
            deregisterValidatorCall, registerValidatorCall, registerValidatorV2Call,
            registerValidatorV3Call, undelegateCall, updateCommissionCall, updateConsensusKeysCall,
            updateConsensusKeysV2Call, updateMetadataUriCall, updateNetworkConfigCall,
            updateP2pAddrCall, updateX25519KeyCall,
        },
        StakeTableV4::{
            StakeTableV4Errors, registerValidatorV4Call, updateConsensusKeysV4Call,
            updateSlhDsaKeyCall,
        },
    },
    stake_table::{StakeTableContractVersion, StateSignatureSol},
};
use hotshot_types::{
    addr::NetAddr,
    light_client::{StateSignature, StateVerKey},
    x25519,
};

use crate::{
    metadata::MetadataUri,
    output::format_esp,
    parse::Commission,
    signature::{Ed448Proof, NodeSignatures, PqProofs, SlhDsaProof},
};

#[derive(Clone)]
pub enum Transaction {
    Approve {
        token: Address,
        spender: Address,
        amount: U256,
    },
    Delegate {
        stake_table: Address,
        validator: Address,
        amount: U256,
    },
    Undelegate {
        stake_table: Address,
        validator: Address,
        amount: U256,
    },
    ClaimWithdrawal {
        stake_table: Address,
        validator: Address,
    },
    ClaimValidatorExit {
        stake_table: Address,
        validator: Address,
    },
    ClaimRewards {
        reward_claim: Address,
        lifetime_rewards: U256,
        auth_data: Bytes,
    },
    RegisterValidator {
        stake_table: Address,
        commission: Commission,
        metadata_uri: MetadataUri,
        payload: NodeSignatures,
        version: StakeTableContractVersion,
        /// Required for V3 registration.
        x25519_key: Option<x25519::PublicKey>,
        /// Required for V3 registration.
        p2p_addr: Option<NetAddr>,
    },
    UpdateConsensusKeys {
        stake_table: Address,
        payload: NodeSignatures,
        version: StakeTableContractVersion,
    },
    /// Register on StakeTable V4, which takes an SLH-DSA key and no BLS key.
    RegisterValidatorV4 {
        stake_table: Address,
        commission: Commission,
        metadata_uri: MetadataUri,
        schnorr_vk: StateVerKey,
        schnorr_signature: StateSignature,
        x25519_key: x25519::PublicKey,
        p2p_addr: NetAddr,
        pq: PqProofs,
    },
    /// Rotate the Schnorr key and both post-quantum keys on StakeTable V4, which keeps the BLS
    /// key.
    UpdateConsensusKeysV4 {
        stake_table: Address,
        schnorr_vk: StateVerKey,
        schnorr_signature: StateSignature,
        pq: PqProofs,
    },
    /// Set or replace the SLH-DSA key and the Ed448 key on StakeTable V4.
    UpdateSlhDsaKey {
        stake_table: Address,
        pq: PqProofs,
    },
    DeregisterValidator {
        stake_table: Address,
    },
    UpdateCommission {
        stake_table: Address,
        new_commission: Commission,
    },
    UpdateMetadataUri {
        stake_table: Address,
        metadata_uri: MetadataUri,
    },
    UpdateNetworkConfig {
        stake_table: Address,
        x25519_key: x25519::PublicKey,
        p2p_addr: NetAddr,
    },
    UpdateX25519Key {
        stake_table: Address,
        x25519_key: x25519::PublicKey,
    },
    UpdateP2pAddr {
        stake_table: Address,
        p2p_addr: NetAddr,
    },
    Transfer {
        token: Address,
        to: Address,
        amount: U256,
    },
}

impl Transaction {
    /// Returns the contract address, encoded calldata, and optional function info for this state
    /// change. Function info is `None` for calls with struct arguments that cannot be represented
    /// as simple string values for Safe TX Builder.
    pub fn calldata(self) -> Result<(Address, Bytes, Option<FunctionInfo>)> {
        Ok(match self {
            Self::Approve {
                token,
                spender,
                amount,
            } => (
                token,
                approveCall {
                    spender,
                    value: amount,
                }
                .abi_encode()
                .into(),
                Some(FunctionInfo {
                    signature: "approve(address spender, uint256 value)".to_string(),
                    args: vec![spender.to_string(), amount.to_string()],
                }),
            ),
            Self::Delegate {
                stake_table,
                validator,
                amount,
            } => (
                stake_table,
                delegateCall { validator, amount }.abi_encode().into(),
                Some(FunctionInfo {
                    signature: "delegate(address validator, uint256 amount)".to_string(),
                    args: vec![validator.to_string(), amount.to_string()],
                }),
            ),
            Self::Undelegate {
                stake_table,
                validator,
                amount,
            } => (
                stake_table,
                undelegateCall { validator, amount }.abi_encode().into(),
                Some(FunctionInfo {
                    signature: "undelegate(address validator, uint256 amount)".to_string(),
                    args: vec![validator.to_string(), amount.to_string()],
                }),
            ),
            Self::ClaimWithdrawal {
                stake_table,
                validator,
            } => (
                stake_table,
                claimWithdrawalCall { validator }.abi_encode().into(),
                Some(FunctionInfo {
                    signature: "claimWithdrawal(address validator)".to_string(),
                    args: vec![validator.to_string()],
                }),
            ),
            Self::ClaimValidatorExit {
                stake_table,
                validator,
            } => (
                stake_table,
                claimValidatorExitCall { validator }.abi_encode().into(),
                Some(FunctionInfo {
                    signature: "claimValidatorExit(address validator)".to_string(),
                    args: vec![validator.to_string()],
                }),
            ),
            Self::ClaimRewards {
                reward_claim,
                lifetime_rewards,
                auth_data,
            } => (
                reward_claim,
                claimRewardsCall {
                    lifetimeRewards: lifetime_rewards,
                    authData: auth_data.clone(),
                }
                .abi_encode()
                .into(),
                Some(FunctionInfo {
                    signature: "claimRewards(uint256 lifetimeRewards, bytes authData)".to_string(),
                    args: vec![lifetime_rewards.to_string(), auth_data.to_string()],
                }),
            ),
            // RegisterValidator and UpdateConsensusKeys use complex struct args (BLS/Schnorr keys)
            // that cannot be represented as simple strings for Safe TX Builder.
            Self::RegisterValidator {
                stake_table,
                commission,
                metadata_uri,
                payload,
                version,
                x25519_key,
                p2p_addr,
            } => match version {
                StakeTableContractVersion::V1 => {
                    if x25519_key.is_some() || p2p_addr.is_some() {
                        bail!(
                            "--x25519-key and --p2p-addr are only supported on StakeTable V3; the \
                             deployed contract is V1"
                        );
                    }
                    (
                        stake_table,
                        registerValidatorCall::from((
                            payload.bls_vk.into(),
                            payload.schnorr_vk.into(),
                            G1PointSol::from(payload.bls_signature).into(),
                            commission.to_evm(),
                        ))
                        .abi_encode()
                        .into(),
                        None,
                    )
                },
                StakeTableContractVersion::V2 => {
                    if x25519_key.is_some() || p2p_addr.is_some() {
                        bail!(
                            "--x25519-key and --p2p-addr are only supported on StakeTable V3; the \
                             deployed contract is V2"
                        );
                    }
                    (
                        stake_table,
                        registerValidatorV2Call::from((
                            payload.bls_vk.into(),
                            payload.schnorr_vk.into(),
                            G1PointSol::from(payload.bls_signature).into(),
                            StateSignatureSol::from(payload.schnorr_signature).into(),
                            commission.to_evm(),
                            metadata_uri.to_string(),
                        ))
                        .abi_encode()
                        .into(),
                        None,
                    )
                },
                StakeTableContractVersion::V3 => (
                    stake_table,
                    registerValidatorV3Call {
                        blsVK: payload.bls_vk.into(),
                        schnorrVK: payload.schnorr_vk.into(),
                        blsSig: G1PointSol::from(payload.bls_signature).into(),
                        schnorrSig: StateSignatureSol::from(payload.schnorr_signature).into(),
                        commission: commission.to_evm(),
                        metadataUri: metadata_uri.to_string(),
                        x25519Key: FixedBytes(
                            x25519_key
                                .context("V3 registration requires --x25519-key")?
                                .as_bytes(),
                        ),
                        p2pAddr: p2p_addr
                            .context("V3 registration requires --p2p-addr")?
                            .to_string(),
                    }
                    .abi_encode()
                    .into(),
                    None,
                ),
                // `registerValidatorV3` reverts on V4.
                StakeTableContractVersion::V4 => {
                    bail!(
                        "StakeTable V4 registration needs an SLH-DSA key: use register-validator \
                         --slh-dsa-private-key"
                    )
                },
            },
            Self::UpdateConsensusKeys {
                stake_table,
                payload,
                version,
            } => match version {
                StakeTableContractVersion::V1 => (
                    stake_table,
                    updateConsensusKeysCall::from((
                        payload.bls_vk.into(),
                        payload.schnorr_vk.into(),
                        G1PointSol::from(payload.bls_signature).into(),
                    ))
                    .abi_encode()
                    .into(),
                    None,
                ),
                StakeTableContractVersion::V2 | StakeTableContractVersion::V3 => (
                    stake_table,
                    updateConsensusKeysV2Call::from((
                        payload.bls_vk.into(),
                        payload.schnorr_vk.into(),
                        G1PointSol::from(payload.bls_signature).into(),
                        StateSignatureSol::from(payload.schnorr_signature).into(),
                    ))
                    .abi_encode()
                    .into(),
                    None,
                ),
                // `updateConsensusKeysV2` reverts on V4.
                StakeTableContractVersion::V4 => {
                    bail!(
                        "StakeTable V4 key updates need an SLH-DSA key: use update-consensus-keys \
                         --slh-dsa-private-key, or update-slh-dsa-key"
                    )
                },
            },
            Self::RegisterValidatorV4 {
                stake_table,
                commission,
                metadata_uri,
                schnorr_vk,
                schnorr_signature,
                x25519_key,
                p2p_addr,
                pq,
            } => (
                stake_table,
                registerValidatorV4Call {
                    schnorrVK: EdOnBN254PointSol::from(schnorr_vk).into(),
                    schnorrSig: StateSignatureSol::from(schnorr_signature).into(),
                    commission: commission.to_evm(),
                    metadataUri: metadata_uri.to_string(),
                    x25519Key: FixedBytes(x25519_key.as_bytes()),
                    p2pAddr: p2p_addr.to_string(),
                    slhDsaVK: slh_dsa_vk_word(&pq.slh_dsa)?,
                    slhDsaSig: slh_dsa_sig_bytes(&pq.slh_dsa),
                    ed448VK: ed448_vk_bytes(&pq.ed448),
                    ed448Sig: ed448_sig_bytes(&pq.ed448),
                }
                .abi_encode()
                .into(),
                None,
            ),
            Self::UpdateConsensusKeysV4 {
                stake_table,
                schnorr_vk,
                schnorr_signature,
                pq,
            } => (
                stake_table,
                updateConsensusKeysV4Call {
                    schnorrVK: EdOnBN254PointSol::from(schnorr_vk).into(),
                    schnorrSig: StateSignatureSol::from(schnorr_signature).into(),
                    slhDsaVK: slh_dsa_vk_word(&pq.slh_dsa)?,
                    slhDsaSig: slh_dsa_sig_bytes(&pq.slh_dsa),
                    ed448VK: ed448_vk_bytes(&pq.ed448),
                    ed448Sig: ed448_sig_bytes(&pq.ed448),
                }
                .abi_encode()
                .into(),
                None,
            ),
            Self::UpdateSlhDsaKey { stake_table, pq } => {
                let slh_dsa_vk = slh_dsa_vk_word(&pq.slh_dsa)?;
                let slh_dsa_sig = slh_dsa_sig_bytes(&pq.slh_dsa);
                let ed448_vk = ed448_vk_bytes(&pq.ed448);
                let ed448_sig = ed448_sig_bytes(&pq.ed448);
                (
                    stake_table,
                    updateSlhDsaKeyCall {
                        slhDsaVK: slh_dsa_vk,
                        slhDsaSig: slh_dsa_sig.clone(),
                        ed448VK: ed448_vk.clone(),
                        ed448Sig: ed448_sig.clone(),
                    }
                    .abi_encode()
                    .into(),
                    Some(FunctionInfo {
                        signature: "updateSlhDsaKey(bytes32 slhDsaVK, bytes slhDsaSig, bytes \
                                    ed448VK, bytes ed448Sig)"
                            .to_string(),
                        args: vec![
                            slh_dsa_vk.to_string(),
                            slh_dsa_sig.to_string(),
                            ed448_vk.to_string(),
                            ed448_sig.to_string(),
                        ],
                    }),
                )
            },
            Self::DeregisterValidator { stake_table } => (
                stake_table,
                deregisterValidatorCall {}.abi_encode().into(),
                Some(FunctionInfo {
                    signature: deregisterValidatorCall::SIGNATURE.to_string(),
                    args: vec![],
                }),
            ),
            Self::UpdateCommission {
                stake_table,
                new_commission,
            } => (
                stake_table,
                updateCommissionCall {
                    newCommission: new_commission.to_evm(),
                }
                .abi_encode()
                .into(),
                Some(FunctionInfo {
                    signature: "updateCommission(uint16 newCommission)".to_string(),
                    args: vec![new_commission.to_evm().to_string()],
                }),
            ),
            Self::UpdateMetadataUri {
                stake_table,
                metadata_uri,
            } => (
                stake_table,
                updateMetadataUriCall {
                    metadataUri: metadata_uri.to_string(),
                }
                .abi_encode()
                .into(),
                Some(FunctionInfo {
                    signature: "updateMetadataUri(string metadataUri)".to_string(),
                    args: vec![metadata_uri.to_string()],
                }),
            ),
            Self::UpdateNetworkConfig {
                stake_table,
                x25519_key,
                p2p_addr,
            } => {
                let x25519_bytes = FixedBytes(x25519_key.as_bytes());
                let p2p_addr_str = p2p_addr.to_string();
                (
                    stake_table,
                    updateNetworkConfigCall {
                        x25519Key: x25519_bytes,
                        p2pAddr: p2p_addr_str.clone(),
                    }
                    .abi_encode()
                    .into(),
                    Some(FunctionInfo {
                        signature: "updateNetworkConfig(bytes32 x25519Key, string p2pAddr)"
                            .to_string(),
                        args: vec![x25519_bytes.to_string(), p2p_addr_str],
                    }),
                )
            },
            Self::UpdateX25519Key {
                stake_table,
                x25519_key,
            } => {
                let x25519_bytes = FixedBytes(x25519_key.as_bytes());
                (
                    stake_table,
                    updateX25519KeyCall {
                        x25519Key: x25519_bytes,
                    }
                    .abi_encode()
                    .into(),
                    Some(FunctionInfo {
                        signature: "updateX25519Key(bytes32 x25519Key)".to_string(),
                        args: vec![x25519_bytes.to_string()],
                    }),
                )
            },
            Self::UpdateP2pAddr {
                stake_table,
                p2p_addr,
            } => {
                let p2p_addr_str = p2p_addr.to_string();
                (
                    stake_table,
                    updateP2pAddrCall {
                        p2pAddr: p2p_addr_str.clone(),
                    }
                    .abi_encode()
                    .into(),
                    Some(FunctionInfo {
                        signature: "updateP2pAddr(string p2pAddr)".to_string(),
                        args: vec![p2p_addr_str],
                    }),
                )
            },
            Self::Transfer { token, to, amount } => (
                token,
                transferCall { to, value: amount }.abi_encode().into(),
                Some(FunctionInfo {
                    signature: "transfer(address to, uint256 value)".to_string(),
                    args: vec![to.to_string(), amount.to_string()],
                }),
            ),
        })
    }

    pub fn description(&self) -> String {
        match self {
            Self::Approve {
                spender, amount, ..
            } => format!("Approve {} ESP for {}", format_esp(*amount), spender),
            Self::Delegate {
                validator, amount, ..
            } => format!(
                "Delegate {} ESP to validator {}",
                format_esp(*amount),
                validator
            ),
            Self::Undelegate {
                validator, amount, ..
            } => format!(
                "Undelegate {} ESP from validator {}",
                format_esp(*amount),
                validator
            ),
            Self::ClaimWithdrawal { validator, .. } => {
                format!("Claim withdrawal for validator {}", validator)
            },
            Self::ClaimValidatorExit { validator, .. } => {
                format!("Claim validator exit for {}", validator)
            },
            Self::ClaimRewards { reward_claim, .. } => {
                format!("Claim rewards from {}", reward_claim)
            },
            Self::RegisterValidator {
                payload,
                commission,
                ..
            } => format!(
                "Register validator {} with {} commission",
                payload.address, commission
            ),
            Self::UpdateConsensusKeys { payload, .. } => {
                format!("Update consensus keys for {}", payload.address)
            },
            Self::RegisterValidatorV4 { commission, pq, .. } => format!(
                "Register validator with {} commission, SLH-DSA key {} and Ed448 key {}",
                commission, pq.slh_dsa.slh_dsa_vk, pq.ed448.ed448_vk
            ),
            Self::UpdateConsensusKeysV4 { pq, .. } => format!(
                "Update the Schnorr key and set SLH-DSA key {} and Ed448 key {}",
                pq.slh_dsa.slh_dsa_vk, pq.ed448.ed448_vk
            ),
            Self::UpdateSlhDsaKey { pq, .. } => format!(
                "Set SLH-DSA key to {} and Ed448 key to {}",
                pq.slh_dsa.slh_dsa_vk, pq.ed448.ed448_vk
            ),
            Self::DeregisterValidator { .. } => "Deregister validator".to_string(),
            Self::UpdateCommission { new_commission, .. } => {
                format!("Update commission to {}", new_commission)
            },
            Self::UpdateMetadataUri { .. } => "Update metadata URI".to_string(),
            Self::UpdateNetworkConfig { .. } => {
                "Set network config (x25519 key and p2p address)".to_string()
            },
            Self::UpdateX25519Key { x25519_key, .. } => {
                format!("Set x25519 key to {}", x25519_key)
            },
            Self::UpdateP2pAddr { p2p_addr, .. } => {
                format!("Set p2p address to {}", p2p_addr)
            },
            Self::Transfer { to, amount, .. } => {
                format!("Transfer {} ESP to {}", format_esp(*amount), to)
            },
        }
    }

    fn to_transaction_request(&self) -> Result<TransactionRequest> {
        let (to, data, _) = self.clone().calldata()?;
        Ok(TransactionRequest::default()
            .to(to)
            .input(TransactionInput::new(data)))
    }

    /// Validates the delegate amount against the minimum required by the contract.
    ///
    /// Currently only validates `Delegate` transactions; other variants pass through.
    pub async fn validate_delegate_amount(&self, provider: &impl Provider) -> Result<()> {
        if let Self::Delegate {
            stake_table,
            amount,
            ..
        } = self
        {
            use hotshot_contract_adapter::sol_types::StakeTableV3;
            let st = StakeTableV3::new(*stake_table, provider);
            let version: StakeTableContractVersion = st.getVersion().call().await?.try_into()?;
            let has_minimum = match version {
                StakeTableContractVersion::V1 => false,
                StakeTableContractVersion::V2
                | StakeTableContractVersion::V3
                | StakeTableContractVersion::V4 => true,
            };
            if has_minimum {
                let min_amount = st.minDelegateAmount().call().await?;
                if amount < &min_amount {
                    bail!(
                        "delegation amount {} is below minimum of {}",
                        format_esp(*amount),
                        format_esp(min_amount)
                    );
                }
            }
        }
        Ok(())
    }

    fn decode_revert<T>(&self, result: impl DecodeRevert<T>) -> Result<T> {
        match self {
            Self::Approve { .. } | Self::Transfer { .. } => {
                result.maybe_decode_revert::<EspTokenErrors>()
            },
            Self::ClaimRewards { .. } => result.maybe_decode_revert::<RewardClaimErrors>(),
            Self::Delegate { .. }
            | Self::Undelegate { .. }
            | Self::ClaimWithdrawal { .. }
            | Self::ClaimValidatorExit { .. }
            | Self::RegisterValidator { .. }
            | Self::UpdateConsensusKeys { .. }
            | Self::DeregisterValidator { .. }
            | Self::UpdateCommission { .. }
            | Self::UpdateMetadataUri { .. }
            | Self::UpdateNetworkConfig { .. }
            | Self::UpdateX25519Key { .. }
            | Self::UpdateP2pAddr { .. } => result.maybe_decode_revert::<StakeTableV3Errors>(),
            Self::RegisterValidatorV4 { .. }
            | Self::UpdateConsensusKeysV4 { .. }
            | Self::UpdateSlhDsaKey { .. } => result.maybe_decode_revert::<StakeTableV4Errors>(),
        }
    }

    pub async fn simulate(&self, provider: &impl Provider, from: Address) -> Result<()> {
        let tx = self.to_transaction_request()?.from(from);
        let result = provider.call(tx).await;
        self.decode_revert(result)
            .context("Transaction simulation failed")?;
        Ok(())
    }

    fn log_intent(&self) {
        tracing::info!("{}", self.description());
    }

    pub async fn send(
        &self,
        provider: impl Provider,
    ) -> Result<PendingTransactionBuilder<Ethereum>> {
        self.log_intent();
        let tx = self.to_transaction_request()?;
        let pending = provider.send_transaction(tx).await;
        self.decode_revert(pending)
    }
}

/// The SLH-DSA key as the `bytes32` StakeTableV4 takes.
pub(crate) fn slh_dsa_vk_word(slh_dsa: &SlhDsaProof) -> Result<FixedBytes<32>> {
    Ok(FixedBytes(slh_dsa.key_bytes()?.into()))
}

fn slh_dsa_sig_bytes(slh_dsa: &SlhDsaProof) -> Bytes {
    Bytes::copy_from_slice(slh_dsa.slh_dsa_signature.as_bytes())
}

pub(crate) fn ed448_vk_bytes(ed448: &Ed448Proof) -> Bytes {
    Bytes::copy_from_slice(ed448.ed448_vk.as_bytes())
}

fn ed448_sig_bytes(ed448: &Ed448Proof) -> Bytes {
    Bytes::copy_from_slice(ed448.ed448_signature.as_bytes())
}

#[cfg(test)]
mod tests {
    use alloy::{json_abi::Function, sol_types::SolCall};
    use hotshot_contract_adapter::sol_types::StakeTableV4::updateSlhDsaKeyCall;

    use super::*;

    /// Verify hand-written named signatures produce the same 4-byte selector as alloy's
    /// `SIGNATURE` const. Catches typos or drift if the Solidity ABI changes.
    #[test]
    fn named_signatures_match_selectors() {
        let cases: &[(&str, [u8; 4])] = &[
            (
                "approve(address spender, uint256 value)",
                approveCall::SELECTOR,
            ),
            (
                "delegate(address validator, uint256 amount)",
                delegateCall::SELECTOR,
            ),
            (
                "undelegate(address validator, uint256 amount)",
                undelegateCall::SELECTOR,
            ),
            (
                "claimWithdrawal(address validator)",
                claimWithdrawalCall::SELECTOR,
            ),
            (
                "claimValidatorExit(address validator)",
                claimValidatorExitCall::SELECTOR,
            ),
            (
                "claimRewards(uint256 lifetimeRewards, bytes authData)",
                claimRewardsCall::SELECTOR,
            ),
            (
                "updateCommission(uint16 newCommission)",
                updateCommissionCall::SELECTOR,
            ),
            (
                "updateMetadataUri(string metadataUri)",
                updateMetadataUriCall::SELECTOR,
            ),
            (
                "transfer(address to, uint256 value)",
                transferCall::SELECTOR,
            ),
            (
                "updateNetworkConfig(bytes32 x25519Key, string p2pAddr)",
                updateNetworkConfigCall::SELECTOR,
            ),
            (
                "updateX25519Key(bytes32 x25519Key)",
                updateX25519KeyCall::SELECTOR,
            ),
            ("updateP2pAddr(string p2pAddr)", updateP2pAddrCall::SELECTOR),
            (
                "updateSlhDsaKey(bytes32 slhDsaVK, bytes slhDsaSig, bytes ed448VK, bytes ed448Sig)",
                updateSlhDsaKeyCall::SELECTOR,
            ),
        ];

        for (named_sig, expected_selector) in cases {
            let func = Function::parse(named_sig)
                .unwrap_or_else(|e| panic!("failed to parse '{named_sig}': {e}"));
            assert_eq!(
                func.selector().as_slice(),
                expected_selector,
                "selector mismatch for '{named_sig}'"
            );
        }
    }
}
