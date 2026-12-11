//! The v2 rendering of the three stake table events `StakeTableV4` adds: each gets its own arm,
//! addresses as `0x` hex, the Schnorr point as the V3 arms show it, and every byte field as the
//! raw bytes of the contract event.

use alloy::primitives::{Address, Bytes, FixedBytes, U256};
use espresso_api::proto::{self, stake_table_event::Event};
use espresso_types::v0_3::StakeTableEvent;
use hotshot_contract_adapter::sol_types::{
    StakeTableV4::{ConsensusKeysUpdatedV4, SlhDsaKeyUpdated, ValidatorRegisteredV4},
    stake_table_v4::EdOnBN254::EdOnBN254Point,
};

#[test]
fn register_v4_renders_every_field() {
    let event = StakeTableEvent::RegisterV4(ValidatorRegisteredV4 {
        account: Address::repeat_byte(0xab),
        schnorrVK: schnorr_point(),
        commission: 1234,
        schnorrSig: Bytes::from(vec![0x51, 0x52, 0x53]),
        metadataUri: "https://example.com/metadata".to_string(),
        x25519Key: FixedBytes([0x25; 32]),
        p2pAddr: "node.example.com:9000".to_string(),
        slhDsaVK: FixedBytes(slh_dsa_key()),
        slhDsaSig: Bytes::from(slh_dsa_sig()),
    });

    assert_eq!(
        proto::StakeTableEvent::from(&event),
        arm(Event::RegisterV4(proto::ValidatorRegisteredV4 {
            account: format!("0x{}", "ab".repeat(20)),
            schnorr_vk: Some(rendered_schnorr_point()),
            commission: 1234,
            schnorr_sig: vec![0x51, 0x52, 0x53],
            metadata_uri: "https://example.com/metadata".to_string(),
            x25519_key: vec![0x25; 32],
            p2p_addr: "node.example.com:9000".to_string(),
            slh_dsa_vk: slh_dsa_key().to_vec(),
            slh_dsa_sig: slh_dsa_sig(),
        }))
    );
}

#[test]
fn slh_dsa_key_update_renders_every_field() {
    let event = StakeTableEvent::SlhDsaKeyUpdate(SlhDsaKeyUpdated {
        validator: Address::repeat_byte(0xcd),
        slhDsaVK: FixedBytes(slh_dsa_key()),
        slhDsaSig: Bytes::from(slh_dsa_sig()),
    });

    assert_eq!(
        proto::StakeTableEvent::from(&event),
        arm(Event::SlhDsaKeyUpdate(proto::SlhDsaKeyUpdated {
            validator: format!("0x{}", "cd".repeat(20)),
            slh_dsa_vk: slh_dsa_key().to_vec(),
            slh_dsa_sig: slh_dsa_sig(),
        }))
    );
}

#[test]
fn key_update_v4_renders_every_field() {
    let event = StakeTableEvent::KeyUpdateV4(ConsensusKeysUpdatedV4 {
        account: Address::repeat_byte(0xef),
        schnorrVK: schnorr_point(),
        schnorrSig: Bytes::from(vec![0x61, 0x62]),
        slhDsaVK: FixedBytes(slh_dsa_key()),
        slhDsaSig: Bytes::from(slh_dsa_sig()),
    });

    assert_eq!(
        proto::StakeTableEvent::from(&event),
        arm(Event::KeyUpdateV4(proto::ConsensusKeysUpdatedV4 {
            account: format!("0x{}", "ef".repeat(20)),
            schnorr_vk: Some(rendered_schnorr_point()),
            schnorr_sig: vec![0x61, 0x62],
            slh_dsa_vk: slh_dsa_key().to_vec(),
            slh_dsa_sig: slh_dsa_sig(),
        }))
    );
}

fn arm(event: Event) -> proto::StakeTableEvent {
    proto::StakeTableEvent { event: Some(event) }
}

fn schnorr_point() -> EdOnBN254Point {
    EdOnBN254Point {
        x: U256::from(0x1234_5678u64),
        y: U256::from(0xabcd_ef01u64),
    }
}

/// `schnorr_point` as the V3 arms render a point: each coordinate as `0x` hex.
fn rendered_schnorr_point() -> proto::EdOnBn254Point {
    proto::EdOnBn254Point {
        x: "0x12345678".to_string(),
        y: "0xabcdef01".to_string(),
    }
}

/// 32 distinct bytes, so that a reordered key does not render the same.
fn slh_dsa_key() -> [u8; 32] {
    std::array::from_fn(|i| 0xa0 + i as u8)
}

/// A signature of the length `StakeTableV4` accepts, with bytes that differ along it.
fn slh_dsa_sig() -> Vec<u8> {
    (0..17_088u32).map(|i| (i % 251) as u8).collect()
}
