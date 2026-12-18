use alloy::{
    network::Ethereum,
    primitives::{Address, FixedBytes},
    providers::{PendingTransactionBuilder, Provider},
};
use anyhow::Result;
use hotshot_contract_adapter::{
    evm::DecodeRevert as _,
    sol_types::StakeTableV3::{self, StakeTableV3Errors},
    stake_table::StakeTableContractVersion,
};
use hotshot_types::{addr::NetAddr, x25519};

use crate::parse::Commission;

/// Update validator commission rate.
///
/// Used by sequencer tests.
pub async fn update_commission(
    provider: impl Provider,
    stake_table_addr: Address,
    new_commission: Commission,
) -> Result<PendingTransactionBuilder<Ethereum>> {
    let stake_table = StakeTableV3::new(stake_table_addr, provider);
    stake_table
        .updateCommission(new_commission.to_evm())
        .send()
        .await
        .maybe_decode_revert::<StakeTableV3Errors>()
}

/// Update validator x25519 key and p2p address.
///
/// Used by sequencer tests.
pub async fn update_network_config(
    provider: impl Provider,
    stake_table_addr: Address,
    x25519_key: x25519::PublicKey,
    p2p_addr: NetAddr,
) -> Result<PendingTransactionBuilder<Ethereum>> {
    let stake_table = StakeTableV3::new(stake_table_addr, provider);
    stake_table
        .updateNetworkConfig(FixedBytes(x25519_key.as_bytes()), p2p_addr.to_string())
        .send()
        .await
        .maybe_decode_revert::<StakeTableV3Errors>()
}

/// Fetch validator commission rate.
///
/// Used by sequencer tests.
pub async fn fetch_commission(
    provider: impl Provider,
    stake_table_addr: Address,
    validator: Address,
) -> Result<Commission> {
    let stake_table = StakeTableV3::new(stake_table_addr, provider);
    let version: StakeTableContractVersion = stake_table.getVersion().call().await?.try_into()?;
    if matches!(version, StakeTableContractVersion::V1) {
        anyhow::bail!("fetching commission is not supported with stake table V1");
    }
    Ok(stake_table
        .commissionTracking(validator)
        .call()
        .await?
        .commission
        .try_into()?)
}

#[cfg(test)]
mod test {
    use alloy::{
        primitives::{Bytes, FixedBytes, U256, utils::parse_ether},
        providers::WalletProvider as _,
    };
    use anyhow::Result;
    use espresso_contract_deployer::build_provider;
    use espresso_types::{
        L1Client,
        v0_3::{Fetcher, StakeTableEvent},
        validators_from_l1_events,
    };
    use hotshot_contract_adapter::{
        sol_types::{
            EdOnBN254PointSol, G1PointSol, G2PointSol,
            StakeTableV3::{self, StakeTableV3Errors},
            StakeTableV4::{self, StakeTableV4Errors},
        },
        stake_table::{
            StateSignatureSol, sign_address_bls, sign_address_ed448, sign_address_schnorr,
            sign_address_slh_dsa,
        },
    };
    use hotshot_types::{addr::NetAddr, ed448::Ed448PrivKey, slh_dsa::SlhDsaPrivKey, x25519};
    use rand::{SeedableRng as _, rngs::StdRng};
    use rstest::rstest;

    use super::*;
    use crate::{
        deploy::TestSystem,
        metadata::MetadataUri,
        receipt::ReceiptExt as _,
        signature::{NodeSignatures, PqProofs},
        transaction::Transaction,
    };

    #[rstest]
    #[case(StakeTableContractVersion::V1)]
    #[case(StakeTableContractVersion::V2)]
    #[case(StakeTableContractVersion::V3)]
    #[case(StakeTableContractVersion::V4)]
    #[tokio::test]
    async fn test_register_validator(#[case] version: StakeTableContractVersion) -> Result<()> {
        let system = TestSystem::deploy_version(version).await?;
        let validator_address = system.deployer_address;
        let payload = NodeSignatures::create(
            validator_address,
            &system.bls_key_pair,
            &system.state_key_pair,
        );

        let metadata_uri = "https://example.com/metadata".parse()?;
        let (x25519_key, p2p_addr): (Option<x25519::PublicKey>, Option<NetAddr>) = match version {
            StakeTableContractVersion::V3 | StakeTableContractVersion::V4 => (
                Some(system.x25519_keypair.public_key()),
                Some("127.0.0.1:8080".parse().unwrap()),
            ),
            StakeTableContractVersion::V1 | StakeTableContractVersion::V2 => (None, None),
        };
        let tx = match version {
            StakeTableContractVersion::V1
            | StakeTableContractVersion::V2
            | StakeTableContractVersion::V3 => Transaction::RegisterValidator {
                stake_table: system.stake_table,
                commission: system.commission,
                metadata_uri,
                payload,
                version,
                x25519_key,
                p2p_addr,
            },
            // V4 registers no BLS key: only the Schnorr proof of the payload, and an SLH-DSA proof.
            StakeTableContractVersion::V4 => Transaction::RegisterValidatorV4 {
                stake_table: system.stake_table,
                commission: system.commission,
                metadata_uri,
                schnorr_vk: payload.schnorr_vk,
                schnorr_signature: payload.schnorr_signature,
                x25519_key: x25519_key.unwrap(),
                p2p_addr: p2p_addr.unwrap(),
                pq: PqProofs::create(validator_address, &system.slh_dsa_key, &system.ed448_key)?,
            },
        };
        let receipt = tx.send(&system.provider).await?.assert_success().await?;

        match version {
            StakeTableContractVersion::V1 => {
                let event = receipt
                    .decoded_log::<StakeTableV3::ValidatorRegistered>()
                    .unwrap();
                assert_eq!(event.account, validator_address);
                assert_eq!(event.commission, system.commission.to_evm());
                assert_eq!(event.blsVk, system.bls_key_pair.ver_key().into());
                assert_eq!(event.schnorrVk, system.state_key_pair.ver_key().into());
            },
            StakeTableContractVersion::V2 => {
                let event = receipt
                    .decoded_log::<StakeTableV3::ValidatorRegisteredV2>()
                    .unwrap();
                assert_eq!(event.account, validator_address);
                assert_eq!(event.commission, system.commission.to_evm());
                assert_eq!(event.metadataUri, "https://example.com/metadata");
                assert_eq!(event.blsVK, system.bls_key_pair.ver_key().into());
                assert_eq!(event.schnorrVK, system.state_key_pair.ver_key().into());
                event.data.authenticate()?;
            },
            StakeTableContractVersion::V3 => {
                let event = receipt
                    .decoded_log::<StakeTableV3::ValidatorRegisteredV3>()
                    .unwrap();
                assert_eq!(event.account, validator_address);
                assert_eq!(event.commission, system.commission.to_evm());
                assert_eq!(event.metadataUri, "https://example.com/metadata");
                let expected_key = system.x25519_keypair.public_key();
                assert_eq!(event.x25519Key, FixedBytes(expected_key.as_bytes()));
                assert_eq!(event.p2pAddr, "127.0.0.1:8080");
            },
            StakeTableContractVersion::V4 => {
                let event = receipt
                    .decoded_log::<StakeTableV4::ValidatorRegisteredV4>()
                    .unwrap();
                assert_eq!(event.account, validator_address);
                assert_eq!(event.commission, system.commission.to_evm());
                assert_eq!(event.metadataUri, "https://example.com/metadata");
                let expected_key = system.x25519_keypair.public_key();
                assert_eq!(event.x25519Key, FixedBytes(expected_key.as_bytes()));
                assert_eq!(event.p2pAddr, "127.0.0.1:8080");
                assert_eq!(event.slhDsaVK, slh_dsa_vk(&system.slh_dsa_key));
                assert_eq!(
                    event.data.authenticate_schnorr()?,
                    system.state_key_pair.ver_key()
                );
                assert_eq!(
                    event.data.authenticate_slh_dsa()?.as_slice(),
                    system.slh_dsa_key.public_key().as_bytes()
                );
            },
        }
        Ok(())
    }

    #[rstest]
    #[case(StakeTableContractVersion::V1)]
    #[case(StakeTableContractVersion::V2)]
    #[case(StakeTableContractVersion::V3)]
    #[case(StakeTableContractVersion::V4)]
    #[tokio::test]
    async fn test_deregister_validator(#[case] version: StakeTableContractVersion) -> Result<()> {
        let system = TestSystem::deploy_version(version).await?;
        system.register_validator().await?;

        let receipt = Transaction::DeregisterValidator {
            stake_table: system.stake_table,
        }
        .send(&system.provider)
        .await?
        .assert_success()
        .await?;

        match version {
            StakeTableContractVersion::V1 => {
                let event = receipt
                    .decoded_log::<StakeTableV3::ValidatorExit>()
                    .unwrap();
                assert_eq!(event.validator, system.deployer_address);
            },
            StakeTableContractVersion::V2
            | StakeTableContractVersion::V3
            | StakeTableContractVersion::V4 => {
                let event = receipt
                    .decoded_log::<StakeTableV3::ValidatorExitV2>()
                    .unwrap();
                assert_eq!(event.validator, system.deployer_address);
                let block = system
                    .provider
                    .get_block_by_number(receipt.block_number.unwrap().into())
                    .await?
                    .unwrap();
                let expected_unlock = block.header.timestamp + system.exit_escrow_period.as_secs();
                assert_eq!(event.unlocksAt, U256::from(expected_unlock));
            },
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_update_consensus_keys() -> Result<()> {
        let system = TestSystem::deploy().await?;
        system.register_validator().await?;
        let validator_address = system.deployer_address;
        let mut rng = StdRng::from_seed([43u8; 32]);
        let keys = TestSystem::gen_keys(&mut rng);
        let payload = NodeSignatures::create(validator_address, &keys.bls, &keys.state);

        let receipt = Transaction::UpdateConsensusKeys {
            stake_table: system.stake_table,
            payload,
            version: StakeTableContractVersion::V2,
        }
        .send(&system.provider)
        .await?
        .assert_success()
        .await?;

        let event = receipt
            .decoded_log::<StakeTableV3::ConsensusKeysUpdatedV2>()
            .unwrap();
        assert_eq!(event.account, system.deployer_address);

        assert_eq!(event.blsVK, keys.bls.ver_key().into());
        assert_eq!(event.schnorrVK, keys.state.ver_key().into());

        event.data.authenticate()?;

        Ok(())
    }

    #[tokio::test]
    async fn test_update_commission() -> Result<()> {
        let system = TestSystem::deploy().await?;

        // Set commission update interval to 1 second for testing
        let stake_table = StakeTableV3::new(system.stake_table, &system.provider);
        stake_table
            .setMinCommissionUpdateInterval(U256::from(1)) // 1 second
            .send()
            .await?
            .assert_success()
            .await?;

        system.register_validator().await?;
        let validator_address = system.deployer_address;
        let new_commission = Commission::try_from("10.50")?;

        // Wait 2 seconds to ensure we're past the interval
        system.anvil_increase_time(U256::from(2)).await?;

        let receipt = Transaction::UpdateCommission {
            stake_table: system.stake_table,
            new_commission,
        }
        .send(&system.provider)
        .await?
        .assert_success()
        .await?;

        let event = receipt
            .decoded_log::<StakeTableV3::CommissionUpdated>()
            .unwrap();
        assert_eq!(event.validator, validator_address);
        assert_eq!(event.newCommission, new_commission.to_evm());

        let fetched_commission =
            fetch_commission(&system.provider, system.stake_table, validator_address).await?;
        assert_eq!(fetched_commission, new_commission);

        Ok(())
    }

    /// Unauthenticated validators (with incorrect schnorr signature) are kept because the contract
    /// allows staking transactions targeting these validators.
    #[tokio::test]
    async fn test_integration_unauthenticated_validator_registered_events_kept() -> Result<()> {
        let system = TestSystem::deploy_version(StakeTableContractVersion::V2).await?;

        // register a validator with correct signature
        system.register_validator().await?;

        // NOTE: we can't register a validator with a bad BLS signature because the contract will revert

        let provider = build_provider(
            "test test test test test test test test test test test junk",
            1,
            system.rpc_url.clone(),
            /* polling_interval */ None,
        );
        let validator_address = provider.default_signer_address();
        let keys = TestSystem::gen_keys(&mut StdRng::from_seed([1u8; 32]));
        let other_keys = TestSystem::gen_keys(&mut StdRng::from_seed([2u8; 32]));

        let bls_vk = G2PointSol::from(keys.bls.ver_key());
        let bls_sig = G1PointSol::from(sign_address_bls(&keys.bls, validator_address));
        let schnorr_vk = EdOnBN254PointSol::from(keys.state.ver_key());

        // create a valid schnorr signature with the *wrong* key
        let schnorr_sig_other_key =
            StateSignatureSol::from(sign_address_schnorr(&other_keys.state, validator_address));

        let stake_table = StakeTableV3::new(system.stake_table, provider);

        // register a validator with the schnorr sig from another key
        let receipt = stake_table
            .registerValidatorV2(
                bls_vk,
                schnorr_vk,
                bls_sig.into(),
                schnorr_sig_other_key.into(),
                Commission::try_from("12.34")?.to_evm(),
                "https://example.com/metadata".to_string(),
            )
            .send()
            .await
            .maybe_decode_revert::<StakeTableV3Errors>()?
            .assert_success()
            .await?;

        let l1 = L1Client::new(vec![system.rpc_url])?;
        let events = Fetcher::fetch_events_from_contract(
            l1,
            system.stake_table,
            Some(0),
            receipt.block_number.unwrap(),
        )
        .await?;

        // verify that both RegisterV2 events are kept
        assert_eq!(events.len(), 2);
        for event in &events {
            assert!(matches!(event.1, StakeTableEvent::RegisterV2(_)));
        }
        Ok(())
    }

    /// Unauthenticated consensus key updates (with incorrect schnorr signature) are removed.
    #[tokio::test]
    async fn test_integration_unauthenticated_update_consensus_keys_events_removed() -> Result<()> {
        let system = TestSystem::deploy_version(StakeTableContractVersion::V2).await?;

        // register a validator with correct signature
        system.register_validator().await?;
        let validator_address = system.deployer_address;

        // NOTE: we can't register a validator with a bad BLS signature because the contract will revert

        let new_keys = TestSystem::gen_keys(&mut StdRng::from_seed([1u8; 32]));
        let other_keys = TestSystem::gen_keys(&mut StdRng::from_seed([2u8; 32]));

        let bls_vk = G2PointSol::from(new_keys.bls.ver_key());
        let bls_sig = G1PointSol::from(sign_address_bls(&new_keys.bls, validator_address));
        let schnorr_vk = EdOnBN254PointSol::from(new_keys.state.ver_key());

        // create a valid schnorr signature with the *wrong* key
        let schnorr_sig_other_key =
            StateSignatureSol::from(sign_address_schnorr(&other_keys.state, validator_address))
                .into();

        let stake_table = StakeTableV3::new(system.stake_table, system.provider);

        // update consensus keys with the schnorr sig from another key
        let receipt = stake_table
            .updateConsensusKeysV2(bls_vk, schnorr_vk, bls_sig.into(), schnorr_sig_other_key)
            .send()
            .await
            .maybe_decode_revert::<StakeTableV3Errors>()?
            .assert_success()
            .await?;

        let l1 = L1Client::new(vec![system.rpc_url])?;
        let events = Fetcher::fetch_events_from_contract(
            l1,
            system.stake_table,
            Some(0),
            receipt.block_number.unwrap(),
        )
        .await?;

        // verify that we only have the RegisterV2 event
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0].1, StakeTableEvent::RegisterV2(_)));

        Ok(())
    }

    /// The events of StakeTableV4, emitted by the contract, through the fetch and the replay.
    ///
    /// The contract checks only the length of an SLH-DSA proof, so it emits a key update with the
    /// proof of another account. The fetch stores that one and the replay skips it.
    #[tokio::test]
    async fn test_integration_stake_table_v4_events_fetched_and_replayed() -> Result<()> {
        let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
        system.register_validator().await?;
        system.delegate(parse_ether("2")?).await?;
        upgrade_to_v4(&system).await?;
        let validator = system.deployer_address;
        let stake_table = StakeTableV4::new(system.stake_table, &system.provider);

        let first_key = SlhDsaPrivKey::generate()?;
        let (ed448_vk, ed448_sig) = ed448_key_and_proof(validator);
        stake_table
            .updateSlhDsaKey(
                slh_dsa_vk(&first_key),
                slh_dsa_proof(&first_key, validator),
                ed448_vk,
                ed448_sig,
            )
            .send()
            .await
            .maybe_decode_revert::<StakeTableV4Errors>()?
            .assert_success()
            .await?;

        let unproven_key = SlhDsaPrivKey::generate()?;
        let proof_for_another_account = slh_dsa_proof(&unproven_key, Address::random());
        let (ed448_vk, ed448_sig) = ed448_key_and_proof(validator);
        stake_table
            .updateSlhDsaKey(
                slh_dsa_vk(&unproven_key),
                proof_for_another_account,
                ed448_vk,
                ed448_sig,
            )
            .send()
            .await
            .maybe_decode_revert::<StakeTableV4Errors>()?
            .assert_success()
            .await?;

        let v4_key = SlhDsaPrivKey::generate()?;
        let v4_validator = register_without_bls_key(&system, &v4_key).await?;

        let new_keys = TestSystem::gen_keys(&mut StdRng::from_seed([2u8; 32]));
        let rotated_key = SlhDsaPrivKey::generate()?;
        let schnorr_sig = sign_address_schnorr(&new_keys.state, validator);
        let (ed448_vk, ed448_sig) = ed448_key_and_proof(validator);
        let receipt = stake_table
            .updateConsensusKeysV4(
                EdOnBN254PointSol::from(new_keys.state.ver_key()).into(),
                StateSignatureSol::from(schnorr_sig).into(),
                slh_dsa_vk(&rotated_key),
                slh_dsa_proof(&rotated_key, validator),
                ed448_vk,
                ed448_sig,
            )
            .send()
            .await
            .maybe_decode_revert::<StakeTableV4Errors>()?
            .assert_success()
            .await?;

        let l1 = L1Client::new(vec![system.rpc_url.clone()])?;
        let events = Fetcher::fetch_events_from_contract(
            l1,
            system.stake_table,
            Some(0),
            receipt.block_number.unwrap(),
        )
        .await?;
        let events: Vec<_> = events.into_iter().map(|(_, event)| event).collect();

        assert!(matches!(
            &events[..],
            [
                StakeTableEvent::RegisterV3(_),
                StakeTableEvent::Delegate(_),
                StakeTableEvent::SlhDsaKeyUpdate(update),
                StakeTableEvent::SlhDsaKeyUpdate(unproven),
                StakeTableEvent::RegisterV4(_),
                StakeTableEvent::Delegate(_),
                StakeTableEvent::KeyUpdateV4(_),
            ] if update.slhDsaVK == slh_dsa_vk(&first_key)
                && unproven.slhDsaVK == slh_dsa_vk(&unproven_key)
        ));

        let (validators, _) = validators_from_l1_events(events.into_iter())?;
        let rotated = &validators[&validator];
        assert_eq!(rotated.slh_dsa_key, Some(slh_dsa_vk(&rotated_key).0.into()));
        assert_eq!(rotated.state_ver_key, Some(new_keys.state.ver_key()));
        let v4_only = &validators[&v4_validator];
        assert_eq!(v4_only.slh_dsa_key, Some(slh_dsa_vk(&v4_key).0.into()));
        assert_eq!(v4_only.stake_table_key, None);
        assert_eq!(v4_only.stake, parse_ether("1")?);

        Ok(())
    }

    /// Register a validator without BLS key from another account, with a delegation to it.
    async fn register_without_bls_key(
        system: &TestSystem,
        slh_dsa_key: &SlhDsaPrivKey,
    ) -> Result<Address> {
        let provider = build_provider(
            "test test test test test test test test test test test junk",
            1,
            system.rpc_url.clone(),
            /* polling_interval */ None,
        );
        let validator = provider.default_signer_address();
        let keys = TestSystem::gen_keys(&mut StdRng::from_seed([1u8; 32]));
        let schnorr_sig = sign_address_schnorr(&keys.state, validator);
        let (ed448_vk, ed448_sig) = ed448_key_and_proof(validator);
        StakeTableV4::new(system.stake_table, provider)
            .registerValidatorV4(
                EdOnBN254PointSol::from(keys.state.ver_key()).into(),
                StateSignatureSol::from(schnorr_sig).into(),
                Commission::try_from("12.34")?.to_evm(),
                "https://example.com/metadata".to_string(),
                FixedBytes(keys.x25519.public_key().as_bytes()),
                keys.p2p_addr.to_string(),
                slh_dsa_vk(slh_dsa_key),
                slh_dsa_proof(slh_dsa_key, validator),
                ed448_vk,
                ed448_sig,
            )
            .send()
            .await
            .maybe_decode_revert::<StakeTableV4Errors>()?
            .assert_success()
            .await?;
        Transaction::Delegate {
            stake_table: system.stake_table,
            validator,
            amount: parse_ether("1")?,
        }
        .send(&system.provider)
        .await?
        .assert_success()
        .await?;
        Ok(validator)
    }

    /// Upgrade the stake table of `system` from V3 to StakeTableV4. The deployer cannot yet.
    async fn upgrade_to_v4(system: &TestSystem) -> Result<()> {
        let implementation = StakeTableV4::deploy(&system.provider).await?;
        let proxy = StakeTableV4::new(system.stake_table, &system.provider);
        let initialize = proxy.initializeV4().calldata().to_owned();
        proxy
            .upgradeToAndCall(*implementation.address(), initialize)
            .send()
            .await
            .maybe_decode_revert::<StakeTableV4Errors>()?
            .assert_success()
            .await?;
        assert_eq!(proxy.getVersion().call().await?.majorVersion, 4);
        Ok(())
    }

    fn slh_dsa_vk(key: &SlhDsaPrivKey) -> FixedBytes<32> {
        FixedBytes::from_slice(key.public_key().as_bytes())
    }

    /// The proof of possession of `key` by `account`.
    fn slh_dsa_proof(key: &SlhDsaPrivKey, account: Address) -> Bytes {
        let signature = sign_address_slh_dsa(key, account).unwrap();
        signature.as_bytes().to_vec().into()
    }

    /// A fresh Ed448 key and its proof of possession by `account`: the public key, then the
    /// signature. StakeTableV4 takes an Ed448 key with each SLH-DSA key, and each key only once.
    fn ed448_key_and_proof(account: Address) -> (Bytes, Bytes) {
        let key = Ed448PrivKey::generate().unwrap();
        let signature = sign_address_ed448(&key, account).unwrap();
        (
            Bytes::copy_from_slice(key.public_key().as_bytes()),
            Bytes::copy_from_slice(signature.as_bytes()),
        )
    }

    #[tokio::test]
    async fn test_update_metadata_uri() -> Result<()> {
        let system = TestSystem::deploy().await?;
        system.register_validator().await?;

        let new_uri: MetadataUri = "https://example.com/updated".parse()?;
        let receipt = Transaction::UpdateMetadataUri {
            stake_table: system.stake_table,
            metadata_uri: new_uri.clone(),
        }
        .send(&system.provider)
        .await?
        .assert_success()
        .await?;

        let event = receipt
            .decoded_log::<StakeTableV3::MetadataUriUpdated>()
            .unwrap();
        assert_eq!(event.validator, system.deployer_address);
        assert_eq!(event.metadataUri, new_uri.to_string());

        Ok(())
    }

    #[tokio::test]
    async fn test_register_validator_with_empty_metadata_uri() -> Result<()> {
        let system = TestSystem::deploy_version(StakeTableContractVersion::V2).await?;
        let validator_address = system.deployer_address;
        let payload = NodeSignatures::create(
            validator_address,
            &system.bls_key_pair,
            &system.state_key_pair,
        );

        let metadata_uri = MetadataUri::empty();
        let receipt = Transaction::RegisterValidator {
            stake_table: system.stake_table,
            commission: system.commission,
            metadata_uri,
            payload,
            version: StakeTableContractVersion::V2,
            x25519_key: None,
            p2p_addr: None,
        }
        .send(&system.provider)
        .await?
        .assert_success()
        .await?;

        let event = receipt
            .decoded_log::<StakeTableV3::ValidatorRegisteredV2>()
            .unwrap();
        assert_eq!(event.account, validator_address);
        assert_eq!(event.commission, system.commission.to_evm());
        assert_eq!(event.metadataUri, "");

        Ok(())
    }

    #[tokio::test]
    async fn test_update_network_config() -> Result<()> {
        let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
        system.register_validator().await?;

        let x25519_key = x25519::PublicKey::try_from(&[1u8; 32][..]).unwrap();
        let p2p_addr: NetAddr = "192.168.1.1:8080".parse().unwrap();

        let p2p_str = p2p_addr.to_string();
        let receipt = Transaction::UpdateNetworkConfig {
            stake_table: system.stake_table,
            x25519_key,
            p2p_addr,
        }
        .send(&system.provider)
        .await?
        .assert_success()
        .await?;

        let x25519_event = receipt
            .decoded_log::<StakeTableV3::X25519KeyUpdated>()
            .unwrap();
        assert_eq!(x25519_event.validator, system.deployer_address);
        assert_eq!(x25519_event.x25519Key, FixedBytes(x25519_key.as_bytes()));

        let p2p_event = receipt
            .decoded_log::<StakeTableV3::P2pAddrUpdated>()
            .unwrap();
        assert_eq!(p2p_event.validator, system.deployer_address);
        assert_eq!(p2p_event.p2pAddr, p2p_str);

        Ok(())
    }

    #[tokio::test]
    async fn test_update_x25519_key() -> Result<()> {
        let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
        system.register_validator().await?;

        let x25519_key = x25519::Keypair::generate().unwrap().public_key();

        let receipt = Transaction::UpdateX25519Key {
            stake_table: system.stake_table,
            x25519_key,
        }
        .send(&system.provider)
        .await?
        .assert_success()
        .await?;

        let event = receipt
            .decoded_log::<StakeTableV3::X25519KeyUpdated>()
            .unwrap();
        assert_eq!(event.validator, system.deployer_address);
        assert_eq!(event.x25519Key, FixedBytes(x25519_key.as_bytes()));

        Ok(())
    }

    #[tokio::test]
    async fn test_update_p2p_addr() -> Result<()> {
        let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
        system.register_validator().await?;

        let p2p_addr: NetAddr = "10.0.0.1:9090".parse().unwrap();
        let p2p_str = p2p_addr.to_string();

        let receipt = Transaction::UpdateP2pAddr {
            stake_table: system.stake_table,
            p2p_addr,
        }
        .send(&system.provider)
        .await?
        .assert_success()
        .await?;

        let event = receipt
            .decoded_log::<StakeTableV3::P2pAddrUpdated>()
            .unwrap();
        assert_eq!(event.validator, system.deployer_address);
        assert_eq!(event.p2pAddr, p2p_str);

        Ok(())
    }

    #[tokio::test]
    async fn test_update_metadata_uri_to_empty() -> Result<()> {
        let system = TestSystem::deploy().await?;
        system.register_validator().await?;

        let metadata_uri = MetadataUri::empty();
        let receipt = Transaction::UpdateMetadataUri {
            stake_table: system.stake_table,
            metadata_uri,
        }
        .send(&system.provider)
        .await?
        .assert_success()
        .await?;

        let event = receipt
            .decoded_log::<StakeTableV3::MetadataUriUpdated>()
            .unwrap();
        assert_eq!(event.validator, system.deployer_address);
        assert_eq!(event.metadataUri, "");

        Ok(())
    }
}
