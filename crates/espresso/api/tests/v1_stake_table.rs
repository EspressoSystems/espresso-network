//! What v1 serves for a stake table, pinned to the current release.
//!
//! The release fixtures are responses of mainnet on release 0.7.0.7, cut to two entries, with the
//! network addresses replaced by documentation ones.

use alloy::primitives::U256;
use espresso_api::v1::node::StakeTableWithEpochNumber;
use espresso_types::{PubKey, SeqTypes};
use hotshot_types::{
    PeerConfig, data::EpochNumber, signature_key::BLSPubKey, traits::signature_key::SignatureKey,
};

#[test]
fn a_release_stake_table_keeps_its_json() {
    let table = release_table();

    assert_eq!(
        serde_json::to_string(&table.stake_table).unwrap(),
        RELEASE_STAKE_TABLE
    );
    assert_eq!(
        serde_json::to_string(&table).unwrap(),
        format!(r#"{{"epoch":910,"stake_table":{RELEASE_STAKE_TABLE}}}"#)
    );
}

/// A configured table, such as the one before the first epoch, which has peers without a network
/// address.
#[test]
fn a_configured_table_keeps_its_json() {
    let configured = StakeTableWithEpochNumber {
        epoch: None,
        stake_table: vec![peer(bls_key(0)), peer(bls_key(1))],
    };

    assert_eq!(
        serde_json::to_string(&configured).unwrap(),
        CONFIGURED_STAKE_TABLE
    );
}

fn release_table() -> StakeTableWithEpochNumber<SeqTypes> {
    StakeTableWithEpochNumber {
        epoch: Some(EpochNumber::new(910)),
        stake_table: serde_json::from_str(RELEASE_STAKE_TABLE).unwrap(),
    }
}

fn peer(key: PubKey) -> PeerConfig<SeqTypes> {
    PeerConfig {
        stake_table_entry: key.stake_table_entry(U256::from(7)),
        ..PeerConfig::test_default()
    }
}

fn bls_key(index: u64) -> PubKey {
    BLSPubKey::generated_from_seed_indexed([1; 32], index)
        .0
        .into()
}

/// `node/stake-table/909` of mainnet on release 0.7.0.7. `node/stake-table/current`, in epoch 910,
/// served the same peers.
const RELEASE_STAKE_TABLE: &str = r#"[{"stake_table_entry":{"stake_key":"BLS_VER_KEY~HV4vKVbdAIsPoAhN7oKRIa-NdJ-FMTQQJ4Ak5RYP_AHpX3wRmSOr0Tan5EywrMB7Zz2_4e8AJDS5BSS3aMAGJLLUCpRsaYm44saZyYgi8xDDBKuzzTfwGvinQgFNctMjY8F8z1jWS5Kjy5maFtrLG9Zlaj23NluyxHPNGEmGzwz-","stake_amount":"0x34de4a6f0c9e902a23de4d"},"state_ver_key":"SCHNORR_VER_KEY~S60yuybl3pHftxdt1NSbU5Z0CtLEk_UDlzSYBlsqAxQqwqI3zqWJGe_m5pqwkW7cmXa6nRqSzFnRKVMRXwMuI3Y","connect_info":{"x25519_key":"7hmD5hY1jcA8QNCfuXxXtyeTvnwBhYcVLeCwU2ppTpZC","p2p_addr":"node.example.com:9977"}},{"stake_table_entry":{"stake_key":"BLS_VER_KEY~TFL5FkfujOwn0w2DONzwQxFb7_XvZLApNueK2IXGMCsB5L-Guun2iAq9ACfZR2zn8uMUF8XSVSDdDJ0dHmemDICFH5fr2hoBb2ZYISbzliD01imRleE2gZq6N281Jb4AziAxAOP-hGov91itHHepnkQLQYlsx3573qBGKRb_V6vy","stake_amount":"0x401da851f5aafff756f475"},"state_ver_key":"SCHNORR_VER_KEY~FFgrW_JkerKL6w5w00mHHD3IwU7rrR4_N1deAtOquw3DcOyzcSHoW4-861JtmI7t3J3hZoczmBIZNn1gUp_QJUI","connect_info":{"x25519_key":"DMWuic9KaFCeYBPhJHrDToRhVUU7pHH8N9oMrUcrDo9X","p2p_addr":"203.0.113.7:9977"}}]"#;

/// What `node/stake-table/current` serves for the configured table of
/// [`a_configured_table_keeps_its_json`].
const CONFIGURED_STAKE_TABLE: &str = r#"{"epoch":null,"stake_table":[{"stake_table_entry":{"stake_key":"BLS_VER_KEY~YUMp62sfuHY4h7Uc3NuiD-iKa5aaJ7XfaoeXFWi4rgUsly6Si9UTSa3GRQfUkEPL0yRu7M3mjMwL9gWKss6VLZBif-5I6gmhfAWiFBkBSn2k4YK8yRYLILBPG0yVZWcgeI-54-yVvFKjR1doeOCIatgPf_ietXK1HzuuKbYvla-U","stake_amount":"0x7"},"state_ver_key":"SCHNORR_VER_KEY~lJqDaVZyM0hWP2Br52IX5FeE-dCAIC-dPX7bL5-qUx-vjbunwe-ENOeZxj6FuOyvDCFzoGeP7yZ0fM995qF-CRE","connect_info":null},{"stake_table_entry":{"stake_key":"BLS_VER_KEY~0m2cPGxajrm6AWkTbBQ6lZ76-I59dVzRxcFOmLxwJCFkNeLIrk7DkLcMKxLGljS1rajJDskWw1kmBC5vFTKjG2VhNVsRjwZlQew7v-WYrq0tOZTmA08_R7AbqK7BIpsL1r1f4fCVG81WiCICAQ0gcEdxZ3nzdCGb535bMGR6PxCK","stake_amount":"0x7"},"state_ver_key":"SCHNORR_VER_KEY~lJqDaVZyM0hWP2Br52IX5FeE-dCAIC-dPX7bL5-qUx-vjbunwe-ENOeZxj6FuOyvDCFzoGeP7yZ0fM995qF-CRE","connect_info":null}]}"#;
