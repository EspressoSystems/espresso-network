//! `sign_address_ed448`: the Ed448 proof of possession that `StakeTableV4` takes beside the
//! SLH-DSA one.
//!
//! The proof signs what the SLH-DSA and BLS proofs sign: the address as `abi.encode` pads it to a
//! 32-byte word, not its 20 raw bytes.

use alloy::{primitives::Address, sol_types::SolValue};
use hotshot_contract_adapter::stake_table::sign_address_ed448;
use hotshot_types::ed448::{self, Ed448PrivKey};

#[test]
fn proof_verifies_over_the_abi_encoded_address() {
    let key = Ed448PrivKey::generate().unwrap();
    let address = Address::random();

    let proof = sign_address_ed448(&key, address).unwrap();

    key.public_key()
        .verify(&address.abi_encode(), &proof)
        .unwrap();
}

#[test]
fn proof_signs_the_address_left_padded_to_a_word() {
    let key = Ed448PrivKey::generate().unwrap();
    let address = Address::random();
    let word = [&[0u8; 12][..], address.as_slice()].concat();

    let proof = sign_address_ed448(&key, address).unwrap();

    key.public_key().verify(&word, &proof).unwrap();
}

#[test]
fn proof_does_not_verify_over_the_raw_address_bytes() {
    let key = Ed448PrivKey::generate().unwrap();
    let address = Address::random();

    let proof = sign_address_ed448(&key, address).unwrap();

    assert_invalid(key.public_key().verify(address.as_slice(), &proof));
}

#[test]
fn proof_does_not_verify_for_another_address() {
    let key = Ed448PrivKey::generate().unwrap();
    let address = Address::random();
    let other = Address::random();
    assert_ne!(address, other);

    let proof = sign_address_ed448(&key, address).unwrap();

    assert_invalid(key.public_key().verify(&other.abi_encode(), &proof));
}

#[test]
fn proof_does_not_verify_under_another_key() {
    let key = Ed448PrivKey::generate().unwrap();
    let other = Ed448PrivKey::generate().unwrap();
    assert_ne!(key.public_key(), other.public_key());
    let address = Address::random();

    let proof = sign_address_ed448(&key, address).unwrap();

    assert_invalid(other.public_key().verify(&address.abi_encode(), &proof));
}

fn assert_invalid(result: Result<(), ed448::Error>) {
    assert!(
        matches!(result, Err(ed448::Error::InvalidSignature)),
        "expected an invalid signature, got {result:?}"
    );
}
