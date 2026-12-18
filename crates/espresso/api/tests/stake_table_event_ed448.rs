//! The Ed448 key and proof of the `StakeTableV4` events, as the v2 stake table events report them.
//!
//! Each V4 event carries the validator's Ed448 public key (57 bytes) and its proof of possession
//! (114 bytes). The v2 message of the event carries both, as the contract emitted them.

use alloy::primitives::{Address, Bytes, FixedBytes, U256};
use espresso_api::proto::{self, stake_table_event::Event};
use espresso_types::v0_3::StakeTableEvent;
use hotshot_contract_adapter::sol_types::{
    StakeTableV4::{ConsensusKeysUpdatedV4, SlhDsaKeyUpdated, ValidatorRegisteredV4},
    stake_table_v4::EdOnBN254::EdOnBN254Point,
};

const ED448_VK_LEN: usize = 57;
const ED448_SIG_LEN: usize = 114;

#[test]
fn register_v4_carries_the_ed448_key_and_proof() {
    let ed448_vk = ed448_vk(1);
    let ed448_sig = ed448_sig(2);
    let event = StakeTableEvent::RegisterV4(ValidatorRegisteredV4 {
        account: Address::repeat_byte(0x11),
        schnorrVK: schnorr_vk(),
        commission: 1234,
        schnorrSig: Bytes::from(vec![0x22; 64]),
        metadataUri: "https://example.com/metadata".to_string(),
        x25519Key: FixedBytes::repeat_byte(0x33),
        p2pAddr: "127.0.0.1:8080".to_string(),
        slhDsaVK: FixedBytes::repeat_byte(0x44),
        slhDsaSig: Bytes::from(vec![0x55; 64]),
        ed448VK: Bytes::from(ed448_vk.clone()),
        ed448Sig: Bytes::from(ed448_sig.clone()),
    });

    let Some(Event::RegisterV4(message)) = proto::StakeTableEvent::from(&event).event else {
        panic!("a RegisterV4 event must render as the RegisterV4 arm");
    };

    assert_eq!(message.ed448_vk, ed448_vk);
    assert_eq!(message.ed448_sig, ed448_sig);
}

#[test]
fn slh_dsa_key_update_carries_the_ed448_key_and_proof() {
    let ed448_vk = ed448_vk(3);
    let ed448_sig = ed448_sig(4);
    let event = StakeTableEvent::SlhDsaKeyUpdate(SlhDsaKeyUpdated {
        validator: Address::repeat_byte(0x12),
        slhDsaVK: FixedBytes::repeat_byte(0x45),
        slhDsaSig: Bytes::from(vec![0x56; 64]),
        ed448VK: Bytes::from(ed448_vk.clone()),
        ed448Sig: Bytes::from(ed448_sig.clone()),
    });

    let Some(Event::SlhDsaKeyUpdate(message)) = proto::StakeTableEvent::from(&event).event else {
        panic!("an SlhDsaKeyUpdate event must render as the SlhDsaKeyUpdate arm");
    };

    assert_eq!(message.ed448_vk, ed448_vk);
    assert_eq!(message.ed448_sig, ed448_sig);
}

#[test]
fn key_update_v4_carries_the_ed448_key_and_proof() {
    let ed448_vk = ed448_vk(5);
    let ed448_sig = ed448_sig(6);
    let event = StakeTableEvent::KeyUpdateV4(ConsensusKeysUpdatedV4 {
        account: Address::repeat_byte(0x13),
        schnorrVK: schnorr_vk(),
        schnorrSig: Bytes::from(vec![0x23; 64]),
        slhDsaVK: FixedBytes::repeat_byte(0x46),
        slhDsaSig: Bytes::from(vec![0x57; 64]),
        ed448VK: Bytes::from(ed448_vk.clone()),
        ed448Sig: Bytes::from(ed448_sig.clone()),
    });

    let Some(Event::KeyUpdateV4(message)) = proto::StakeTableEvent::from(&event).event else {
        panic!("a KeyUpdateV4 event must render as the KeyUpdateV4 arm");
    };

    assert_eq!(message.ed448_vk, ed448_vk);
    assert_eq!(message.ed448_sig, ed448_sig);
}

fn schnorr_vk() -> EdOnBN254Point {
    EdOnBN254Point {
        x: U256::from(7),
        y: U256::from(9),
    }
}

/// 57 bytes, different for each seed.
fn ed448_vk(seed: u8) -> Vec<u8> {
    distinct_bytes(seed, ED448_VK_LEN)
}

/// 114 bytes, different for each seed and from the key bytes of the same seed.
fn ed448_sig(seed: u8) -> Vec<u8> {
    distinct_bytes(seed.wrapping_mul(29).wrapping_add(101), ED448_SIG_LEN)
}

fn distinct_bytes(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| {
            seed.wrapping_mul(17)
                .wrapping_add((i as u8).wrapping_mul(37))
                ^ 0x80
        })
        .collect()
}
