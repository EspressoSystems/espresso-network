//! The hybrid consensus key of a registered validator: from `SLH_DSA_VERSION` on, a stake table
//! names a validator by its SLH-DSA key and its Ed448 key together. `consensus_key` of the
//! SLH-DSA scheme is that pair, built from the two keys' bytes, and `ensure_eligible` keeps a
//! validator without an Ed448 key out from that version on. Below it nothing changes.

use alloy::primitives::{Address, U256};
use espresso_types::{
    PubKey,
    v0_3::{AuthenticatedValidator, IneligibleValidator, RegisteredValidator},
};
use hotshot_contract_adapter::stake_table::{Ed448KeyBytes, SlhDsaKeyBytes};
use hotshot_types::{
    addr::NetAddr,
    ed448::Ed448PubKey,
    hybrid::HybridPubKey,
    light_client::StateVerKey,
    signature_key::BLSPubKey,
    slh_dsa::SlhDsaPubKey,
    traits::signature_key::{SchemeId, SignatureKey, StateSignatureKey},
    x25519,
};
use versions::{MAX_SUPPORTED_VERSION, NEW_PROTOCOL_VERSION, SLH_DSA_VERSION, version};

// consensus_key

/// Also for a validator without a BLS key, which may register from `SLH_DSA_VERSION` on.
#[test]
fn consensus_key_of_slh_dsa_scheme_is_the_pair_of_the_slh_dsa_and_ed448_keys() {
    let with_bls = with_both_keys(validator(1), 1);
    let without_bls = RegisteredValidator {
        stake_table_key: None,
        ..with_bls.clone()
    };

    for v in [with_bls, without_bls] {
        let case = format!("BLS key: {}", v.stake_table_key.is_some());
        let expected = HybridPubKey::new(
            SlhDsaPubKey::try_from(v.slh_dsa_key.unwrap().as_slice()).unwrap(),
            Ed448PubKey::try_from(v.ed448_key.unwrap().as_slice()).unwrap(),
        );

        assert_eq!(
            authenticated(v).consensus_key(SchemeId::Hybrid),
            Some(PubKey::Hybrid(expected)),
            "{case}"
        );
    }
}

#[test]
fn consensus_key_of_slh_dsa_scheme_is_none_without_both_keys() {
    let cases = [
        ("SLH-DSA key only", with_slh_dsa_key(validator(2), 2)),
        ("Ed448 key only", with_ed448_key(validator(2), 2)),
        ("neither key", validator(2)),
    ];

    for (case, v) in cases {
        assert_eq!(
            authenticated(v).consensus_key(SchemeId::Hybrid),
            None,
            "{case}"
        );
    }
}

// ensure_eligible

#[test]
fn ensure_eligible_from_slh_dsa_version_requires_an_ed448_key() {
    for protocol_version in [SLH_DSA_VERSION, version(0, 9)] {
        let without_key = authenticated(with_slh_dsa_key(validator(3), 3));
        let result = without_key.ensure_eligible(protocol_version);
        assert!(
            matches!(result, Err(IneligibleValidator::MissingEd448Key)),
            "version {protocol_version}, SLH-DSA key only: expected MissingEd448Key, got \
             {result:?}"
        );

        let with_key = authenticated(with_both_keys(validator(3), 3));
        let result = with_key.ensure_eligible(protocol_version);
        assert!(
            result.is_ok(),
            "version {protocol_version}, both keys: expected Ok, got {result:?}"
        );
    }
}

/// A validator that lacks the SLH-DSA key is told about it first, with or without an Ed448 key.
/// The first assertion shows that the Ed448 key is checked at all, so the others show the order.
#[test]
fn ensure_eligible_from_slh_dsa_version_checks_the_slh_dsa_key_first() {
    let result = authenticated(with_slh_dsa_key(validator(4), 4)).ensure_eligible(SLH_DSA_VERSION);
    assert!(
        matches!(result, Err(IneligibleValidator::MissingEd448Key)),
        "SLH-DSA key only: expected MissingEd448Key, got {result:?}"
    );

    let cases = [
        ("neither key", validator(4)),
        ("Ed448 key only", with_ed448_key(validator(4), 4)),
    ];
    for (case, v) in cases {
        let result = authenticated(v).ensure_eligible(SLH_DSA_VERSION);
        assert!(
            matches!(result, Err(IneligibleValidator::MissingSlhDsaKey)),
            "{case}: expected MissingSlhDsaKey, got {result:?}"
        );
    }
}

/// The validator with only an SLH-DSA key is ineligible at `SLH_DSA_VERSION`, so its eligibility
/// below that version shows that the Ed448 key is required there only.
#[test]
fn ensure_eligible_below_slh_dsa_version_needs_no_ed448_key() {
    let result = authenticated(with_slh_dsa_key(validator(5), 5)).ensure_eligible(SLH_DSA_VERSION);
    assert!(
        matches!(result, Err(IneligibleValidator::MissingEd448Key)),
        "version {SLH_DSA_VERSION}: expected MissingEd448Key, got {result:?}"
    );

    for protocol_version in [version(0, 5), NEW_PROTOCOL_VERSION, MAX_SUPPORTED_VERSION] {
        let cases = [
            ("SLH-DSA key only", with_slh_dsa_key(validator(5), 5)),
            ("neither key", validator(5)),
        ];
        for (case, v) in cases {
            let result = authenticated(v).ensure_eligible(protocol_version);
            assert!(
                result.is_ok(),
                "version {protocol_version}, {case}: expected Ok, got {result:?}"
            );
        }
    }
}

/// An authenticated validator with stake, a delegator, a BLS key, an x25519 key and a valid p2p
/// address: eligible at every version before `SLH_DSA_VERSION`. It has neither an SLH-DSA key nor
/// an Ed448 key.
fn validator(seed: u8) -> RegisteredValidator<BLSPubKey> {
    let account = Address::repeat_byte(seed);
    let delegator = Address::repeat_byte(seed.wrapping_add(100));
    RegisteredValidator {
        account,
        stake_table_key: Some(BLSPubKey::generated_from_seed_indexed([seed; 32], 0).0),
        state_ver_key: Some(StateVerKey::generated_from_seed_indexed([seed; 32], 0).0),
        stake: U256::from(1000),
        commission: 500,
        delegators: [(delegator, U256::from(1000))].into_iter().collect(),
        authenticated: true,
        x25519_key: Some(
            x25519::Keypair::generated_from_seed_indexed([seed; 32], 0)
                .unwrap()
                .public_key(),
        ),
        p2p_addr: Some(NetAddr::named(
            format!("validator-{seed}.example.com"),
            9000,
        )),
        slh_dsa_key: None,
        ed448_key: None,
    }
}

fn with_both_keys(v: RegisteredValidator<BLSPubKey>, seed: u8) -> RegisteredValidator<BLSPubKey> {
    with_ed448_key(with_slh_dsa_key(v, seed), seed)
}

fn with_slh_dsa_key(v: RegisteredValidator<BLSPubKey>, seed: u8) -> RegisteredValidator<BLSPubKey> {
    RegisteredValidator {
        slh_dsa_key: Some(SlhDsaKeyBytes::from([seed; 32])),
        ..v
    }
}

/// The validator with an Ed448 key of 57 distinct bytes. Any 57 bytes are an Ed448 public key.
fn with_ed448_key(v: RegisteredValidator<BLSPubKey>, seed: u8) -> RegisteredValidator<BLSPubKey> {
    let bytes = std::array::from_fn(|i| seed.wrapping_add((i as u8).wrapping_mul(37)));
    RegisteredValidator {
        ed448_key: Some(Ed448KeyBytes::from(bytes)),
        ..v
    }
}

fn authenticated(v: RegisteredValidator<BLSPubKey>) -> AuthenticatedValidator<BLSPubKey> {
    let account = v.account;
    AuthenticatedValidator::try_from(v)
        .unwrap_or_else(|err| panic!("validator {account} was rejected: {err}"))
}
