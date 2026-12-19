//! An Ed448 proof that the node cannot check, because OpenSSL fails, is not an invalid proof. Such
//! a node still decides an event whose SLH-DSA signature has a wrong length: SLH-DSA is checked
//! first, and its length check needs no OpenSSL.
//!
//! The test makes OpenSSL fail by pointing `OPENSSL_CONF` at a config that loads only the `null`
//! provider, which has no algorithms. OpenSSL reads that variable once, at its first call in the
//! process, and the change lasts for the whole process. So this file holds a single test, which
//! sets the variable before any OpenSSL call: `cargo test` runs the tests of one file in one
//! process, and each file under `tests/` is its own binary.

use std::path::PathBuf;

use alloy::primitives::{Address, Bytes, FixedBytes};
use hotshot_contract_adapter::{
    sol_types::{
        EdOnBN254PointSol,
        StakeTableV4::{ConsensusKeysUpdatedV4, SlhDsaKeyUpdated, ValidatorRegisteredV4},
    },
    stake_table::{
        Ed448KeyBytes, StakeTableSolError, StateSignatureSol, authenticate_ed448_sig,
        sign_address_schnorr,
    },
};
use hotshot_types::{
    ed448::{self, Ed448PubKey, Ed448Signature},
    light_client::StateKeyPair,
    slh_dsa::{self, ConsensusParameterSet, ParameterSet},
};

/// A verifier that could not run is not an invalid proof: reading it as one would drop the keys
/// on this node only.
#[test]
fn openssl_failure_is_internal_not_an_invalid_ed448_proof() {
    let config = null_provider_config();
    // SAFETY: this is the only test of this binary, so no other thread reads the environment.
    unsafe { std::env::set_var("OPENSSL_CONF", &config) };

    let key = Ed448KeyBytes::from([7u8; Ed448PubKey::LEN]);
    let account = Address::repeat_byte(0x11);
    let sig = vec![0xa5; Ed448Signature::LEN];

    assert_openssl_fails(&key, &sig);
    // OpenSSL has read the config by now.
    std::fs::remove_file(&config).unwrap();

    let result = authenticate_ed448_sig(&key, account, &sig);
    assert!(
        matches!(
            result,
            Err(StakeTableSolError::Ed448Internal(ed448::Error::OpenSsl(_)))
        ),
        "authenticate_ed448_sig: {result:?}"
    );

    for (method, result) in authenticate_v4_events_with_short_slh_dsa_sig(&key, account, &sig) {
        assert!(
            matches!(
                result,
                Err(StakeTableSolError::InvalidSlhDsaSignature(
                    slh_dsa::Error::SignatureLength { .. }
                ))
            ),
            "{method}: {result:?}"
        );
    }
}

/// Guards the setup: with a working OpenSSL the arbitrary signature is invalid, and the test
/// would fail for a reason other than the one it checks.
fn assert_openssl_fails(key: &Ed448KeyBytes, sig: &[u8]) {
    let key = Ed448PubKey::try_from(key.as_slice()).unwrap();
    let sig = Ed448Signature::try_from(sig).unwrap();
    let result = key.verify(b"any message", &sig);
    assert!(
        matches!(result, Err(ed448::Error::OpenSsl(_))),
        "setup: OpenSSL must fail under the null provider: {result:?}"
    );
}

/// Runs `authenticate_hybrid` of each `StakeTableV4` event, with an SLH-DSA signature one byte
/// short and the given Ed448 key and signature.
///
/// The Schnorr proofs are valid: `ConsensusKeysUpdatedV4` checks the Schnorr proof first, and
/// must get past it to reach the post-quantum checks.
fn authenticate_v4_events_with_short_slh_dsa_sig(
    ed448_key: &Ed448KeyBytes,
    account: Address,
    ed448_sig: &[u8],
) -> [(&'static str, Result<(), StakeTableSolError>); 3] {
    let schnorr = StateKeyPair::generate();
    let schnorr_vk = EdOnBN254PointSol::from(schnorr.ver_key());
    let schnorr_sig: Bytes =
        StateSignatureSol::from(sign_address_schnorr(&schnorr, account)).into();
    let slh_dsa_vk = FixedBytes([7u8; 32]);
    let short_slh_dsa_sig = Bytes::from(vec![0xa5; ConsensusParameterSet::SIGNATURE_LEN - 1]);
    let ed448_vk = Bytes::copy_from_slice(ed448_key.as_slice());
    let ed448_sig = Bytes::copy_from_slice(ed448_sig);

    let registration = ValidatorRegisteredV4 {
        account,
        schnorrVK: schnorr_vk.into(),
        commission: 500,
        schnorrSig: schnorr_sig.clone(),
        metadataUri: "https://example.com/metadata".to_string(),
        x25519Key: FixedBytes([0x25; 32]),
        p2pAddr: "127.0.0.1:9000".to_string(),
        slhDsaVK: slh_dsa_vk,
        slhDsaSig: short_slh_dsa_sig.clone(),
        ed448VK: ed448_vk.clone(),
        ed448Sig: ed448_sig.clone(),
    };
    let slh_dsa_key_update = SlhDsaKeyUpdated {
        validator: account,
        slhDsaVK: slh_dsa_vk,
        slhDsaSig: short_slh_dsa_sig.clone(),
        ed448VK: ed448_vk.clone(),
        ed448Sig: ed448_sig.clone(),
    };
    let key_update = ConsensusKeysUpdatedV4 {
        account,
        schnorrVK: schnorr_vk.into(),
        schnorrSig: schnorr_sig,
        slhDsaVK: slh_dsa_vk,
        slhDsaSig: short_slh_dsa_sig,
        ed448VK: ed448_vk,
        ed448Sig: ed448_sig,
    };
    [
        (
            "ValidatorRegisteredV4::authenticate_hybrid",
            registration.authenticate_hybrid().map(drop),
        ),
        (
            "SlhDsaKeyUpdated::authenticate_hybrid",
            slh_dsa_key_update.authenticate_hybrid().map(drop),
        ),
        (
            "ConsensusKeysUpdatedV4::authenticate_hybrid",
            key_update.authenticate_hybrid().map(drop),
        ),
    ]
}

/// Writes an OpenSSL config that activates only the `null` provider, and returns its path.
///
/// It goes to the system temp directory: CI runs the tests from a nextest archive on another
/// machine, where the build-time `CARGO_TARGET_TMPDIR` does not exist.
fn null_provider_config() -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "openssl_failure_is_internal_not_an_invalid_ed448_proof-{}.cnf",
        std::process::id()
    ));
    std::fs::write(
        &path,
        "openssl_conf = openssl_init\n[openssl_init]\nproviders = \
         provider_sect\n[provider_sect]\nnull = null_sect\n[null_sect]\nactivate = 1\n",
    )
    .unwrap();
    path
}
