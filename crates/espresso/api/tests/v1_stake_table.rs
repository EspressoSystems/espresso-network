//! What v1 serves for a stake table, pinned to the current release.
//!
//! The release fixtures are responses of mainnet on release 0.7.0.7, cut to two entries, with the
//! network addresses replaced by documentation ones.

use espresso_api::v1::node::{CurrentStakeTable, StakeTablePeer, StakeTableWithEpochNumber};
use espresso_types::{SeqTypes, ValidatorAccounts};
use hotshot_types::{PeerConfig, data::EpochNumber};
use serde_json::{Value, json};
use vbs::{BinarySerializer, Serializer, version::StaticVersion};

use self::common::{bls_key, peer};

mod common;

#[test]
fn a_release_stake_table_keeps_its_json() {
    let rendered = CurrentStakeTable::new(release_table(), &ValidatorAccounts::new());

    assert_eq!(
        serde_json::to_string(&rendered.stake_table).unwrap(),
        RELEASE_STAKE_TABLE
    );
    assert_eq!(
        serde_json::to_string(&rendered).unwrap(),
        format!(r#"{{"epoch":910,"stake_table":{RELEASE_STAKE_TABLE}}}"#)
    );
}

#[test]
fn a_table_selected_from_l1_adds_the_account_of_each_peer() {
    let rendered = CurrentStakeTable::new(release_table(), &release_accounts());

    let mut expected: Value = serde_json::from_str(RELEASE_STAKE_TABLE).unwrap();
    for (peer, account) in expected
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .zip(RELEASE_ACCOUNTS)
    {
        peer["account"] = json!(account);
    }
    assert_eq!(
        serde_json::to_value(&rendered.stake_table).unwrap(),
        expected
    );
}

// The deployer, node-metrics and tests read `node/stake-table/{epoch}` as `Vec<PeerConfig>`, and
// `node/stake-table/current` as `StakeTableWithEpochNumber`.
#[test]
fn a_table_with_accounts_parses_as_the_release_types() {
    let table = release_table();
    let rendered = CurrentStakeTable::new(release_table(), &release_accounts());
    let by_epoch = serde_json::to_string(&rendered.stake_table).unwrap();
    let current = serde_json::to_string(&rendered).unwrap();

    let peers: Vec<PeerConfig<SeqTypes>> = serde_json::from_str(&by_epoch).unwrap();
    let current: StakeTableWithEpochNumber<SeqTypes> = serde_json::from_str(&current).unwrap();

    assert_eq!(peers, table.stake_table);
    assert_eq!(current.epoch, table.epoch);
    assert_eq!(current.stake_table, table.stake_table);
    let with_accounts: Vec<StakeTablePeer> = serde_json::from_str(&by_epoch).unwrap();
    assert_eq!(with_accounts, rendered.stake_table);
}

// The routes serve a peer through `StakeTablePeer`, so one without an account has to be the bytes
// its `PeerConfig` is, with or without a network address.
#[test]
fn a_peer_without_an_account_is_the_json_of_its_peer_config() {
    let peers = release_table()
        .stake_table
        .into_iter()
        .chain([peer(bls_key(0))]);
    for peer in peers {
        let rendered = StakeTablePeer::new(peer.clone(), &ValidatorAccounts::new());

        assert_eq!(
            serde_json::to_string(&rendered).unwrap(),
            serde_json::to_string(&peer).unwrap()
        );
    }
}

// What keeps the JSON a `PeerConfig`'s, flattening, has no binary form. A route that served a
// peer in the binary format would fail on every request instead of writing bytes no client reads.
#[test]
fn a_peer_has_no_binary_form() {
    let rendered = StakeTablePeer::new(peer(bls_key(0)), &ValidatorAccounts::new());

    assert!(Serializer::<StaticVersion<0, 1>>::serialize(&rendered).is_err());
}

/// A configured table, such as the one before the first epoch, which has peers without a network
/// address.
#[test]
fn a_configured_table_keeps_its_json() {
    let configured = StakeTableWithEpochNumber {
        epoch: None,
        stake_table: vec![peer(bls_key(0)), peer(bls_key(1))],
    };
    let rendered = CurrentStakeTable::new(configured, &ValidatorAccounts::new());

    assert_eq!(
        serde_json::to_string(&rendered).unwrap(),
        CONFIGURED_STAKE_TABLE
    );
    // A node that predates the account serves every table in this shape.
    let parsed: CurrentStakeTable = serde_json::from_str(CONFIGURED_STAKE_TABLE).unwrap();
    assert_eq!(parsed, rendered);
}

fn release_table() -> StakeTableWithEpochNumber<SeqTypes> {
    StakeTableWithEpochNumber {
        epoch: Some(EpochNumber::new(910)),
        stake_table: serde_json::from_str(RELEASE_STAKE_TABLE).unwrap(),
    }
}

/// The accounts mainnet's `node/validators/910` gives the peers of [`RELEASE_STAKE_TABLE`].
fn release_accounts() -> ValidatorAccounts {
    release_table()
        .stake_table
        .iter()
        .zip(RELEASE_ACCOUNTS)
        .map(|(peer, account)| (peer.stake_table_entry.stake_key, account.parse().unwrap()))
        .collect()
}

/// `node/stake-table/909` of mainnet on release 0.7.0.7. `node/stake-table/current`, in epoch 910,
/// served the same peers.
const RELEASE_STAKE_TABLE: &str = r#"[{"stake_table_entry":{"stake_key":"BLS_VER_KEY~HV4vKVbdAIsPoAhN7oKRIa-NdJ-FMTQQJ4Ak5RYP_AHpX3wRmSOr0Tan5EywrMB7Zz2_4e8AJDS5BSS3aMAGJLLUCpRsaYm44saZyYgi8xDDBKuzzTfwGvinQgFNctMjY8F8z1jWS5Kjy5maFtrLG9Zlaj23NluyxHPNGEmGzwz-","stake_amount":"0x34de4a6f0c9e902a23de4d"},"state_ver_key":"SCHNORR_VER_KEY~S60yuybl3pHftxdt1NSbU5Z0CtLEk_UDlzSYBlsqAxQqwqI3zqWJGe_m5pqwkW7cmXa6nRqSzFnRKVMRXwMuI3Y","connect_info":{"x25519_key":"7hmD5hY1jcA8QNCfuXxXtyeTvnwBhYcVLeCwU2ppTpZC","p2p_addr":"node.example.com:9977"}},{"stake_table_entry":{"stake_key":"BLS_VER_KEY~TFL5FkfujOwn0w2DONzwQxFb7_XvZLApNueK2IXGMCsB5L-Guun2iAq9ACfZR2zn8uMUF8XSVSDdDJ0dHmemDICFH5fr2hoBb2ZYISbzliD01imRleE2gZq6N281Jb4AziAxAOP-hGov91itHHepnkQLQYlsx3573qBGKRb_V6vy","stake_amount":"0x401da851f5aafff756f475"},"state_ver_key":"SCHNORR_VER_KEY~FFgrW_JkerKL6w5w00mHHD3IwU7rrR4_N1deAtOquw3DcOyzcSHoW4-861JtmI7t3J3hZoczmBIZNn1gUp_QJUI","connect_info":{"x25519_key":"DMWuic9KaFCeYBPhJHrDToRhVUU7pHH8N9oMrUcrDo9X","p2p_addr":"203.0.113.7:9977"}}]"#;

const RELEASE_ACCOUNTS: [&str; 2] = [
    "0x18f788c44b7f747bc478274fafcd3a4991669eb3",
    "0x985f7272bdff91c00d6f424a666008472c5ec46c",
];

/// What `node/stake-table/current` serves for the configured table of
/// [`a_configured_table_keeps_its_json`].
const CONFIGURED_STAKE_TABLE: &str = r#"{"epoch":null,"stake_table":[{"stake_table_entry":{"stake_key":"BLS_VER_KEY~YUMp62sfuHY4h7Uc3NuiD-iKa5aaJ7XfaoeXFWi4rgUsly6Si9UTSa3GRQfUkEPL0yRu7M3mjMwL9gWKss6VLZBif-5I6gmhfAWiFBkBSn2k4YK8yRYLILBPG0yVZWcgeI-54-yVvFKjR1doeOCIatgPf_ietXK1HzuuKbYvla-U","stake_amount":"0x7"},"state_ver_key":"SCHNORR_VER_KEY~lJqDaVZyM0hWP2Br52IX5FeE-dCAIC-dPX7bL5-qUx-vjbunwe-ENOeZxj6FuOyvDCFzoGeP7yZ0fM995qF-CRE","connect_info":null},{"stake_table_entry":{"stake_key":"BLS_VER_KEY~0m2cPGxajrm6AWkTbBQ6lZ76-I59dVzRxcFOmLxwJCFkNeLIrk7DkLcMKxLGljS1rajJDskWw1kmBC5vFTKjG2VhNVsRjwZlQew7v-WYrq0tOZTmA08_R7AbqK7BIpsL1r1f4fCVG81WiCICAQ0gcEdxZ3nzdCGb535bMGR6PxCK","stake_amount":"0x7"},"state_ver_key":"SCHNORR_VER_KEY~lJqDaVZyM0hWP2Br52IX5FeE-dCAIC-dPX7bL5-qUx-vjbunwe-ENOeZxj6FuOyvDCFzoGeP7yZ0fM995qF-CRE","connect_info":null}]}"#;
