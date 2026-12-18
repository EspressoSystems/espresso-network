//! An SLH-DSA proof that the node cannot check, because OpenSSL fails, is not an invalid proof.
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
        SlhDsaKeyBytes, StakeTableSolError, StateSignatureSol, authenticate_slh_dsa_sig,
        sign_address_schnorr,
    },
};
use hotshot_types::{
    light_client::StateKeyPair,
    slh_dsa::{self, ConsensusParameterSet, ParameterSet, SlhDsaPubKey},
};

const SIG_LEN: usize = ConsensusParameterSet::SIGNATURE_LEN;

#[test]
fn openssl_failure_is_internal_not_an_invalid_proof() {
    let config = null_provider_config();
    // SAFETY: this is the only test of this binary, so no other thread reads the environment.
    unsafe { std::env::set_var("OPENSSL_CONF", &config) };

    let key = FixedBytes([7u8; 32]);
    let account = Address::repeat_byte(0x11);
    let sig = vec![0xa5; SIG_LEN];

    assert_openssl_fails(key, &sig);
    // OpenSSL has read the config by now.
    std::fs::remove_file(&config).unwrap();

    let result = authenticate_slh_dsa_sig(&SlhDsaKeyBytes::from(key.0), account, &sig);
    assert_internal("authenticate_slh_dsa_sig", result);

    for (method, result) in authenticate_v4_events(key, account, sig.into()) {
        assert_internal(method, result);
    }
}

/// Guards the setup: with a working OpenSSL the arbitrary signature is invalid, and the test
/// would fail for a reason other than the one it checks.
fn assert_openssl_fails(key: FixedBytes<32>, sig: &[u8]) {
    let key = SlhDsaPubKey::try_from(key.as_slice()).unwrap();
    let sig = sig.try_into().unwrap();
    let result = key.verify(b"any message", &sig);
    assert!(
        matches!(result, Err(slh_dsa::Error::OpenSsl(_))),
        "setup: OpenSSL must fail under the null provider: {result:?}"
    );
}

#[track_caller]
fn assert_internal<T: std::fmt::Debug>(method: &str, result: Result<T, StakeTableSolError>) {
    assert!(
        matches!(
            result,
            Err(StakeTableSolError::SlhDsaInternal(slh_dsa::Error::OpenSsl(
                _
            )))
        ),
        "{method}: {result:?}"
    );
}

/// Runs the SLH-DSA check of each `StakeTableV4` event that carries a proof.
///
/// The Schnorr proofs are valid: `authenticate` checks the Schnorr proof first, and must get
/// past it to reach the SLH-DSA check.
fn authenticate_v4_events(
    key: FixedBytes<32>,
    account: Address,
    sig: Bytes,
) -> [(&'static str, Result<(), StakeTableSolError>); 3] {
    let schnorr = StateKeyPair::generate();
    let schnorr_vk = EdOnBN254PointSol::from(schnorr.ver_key());
    let schnorr_sig: Bytes =
        StateSignatureSol::from(sign_address_schnorr(&schnorr, account)).into();

    let registration = ValidatorRegisteredV4 {
        account,
        schnorrVK: schnorr_vk.into(),
        commission: 500,
        schnorrSig: schnorr_sig.clone(),
        metadataUri: "https://example.com/metadata".to_string(),
        x25519Key: FixedBytes([0x25; 32]),
        p2pAddr: "127.0.0.1:9000".to_string(),
        slhDsaVK: key,
        slhDsaSig: sig.clone(),
        ed448VK: Bytes::new(),
        ed448Sig: Bytes::new(),
    };
    let key_update = ConsensusKeysUpdatedV4 {
        account,
        schnorrVK: schnorr_vk.into(),
        schnorrSig: schnorr_sig,
        slhDsaVK: key,
        slhDsaSig: sig.clone(),
        ed448VK: Bytes::new(),
        ed448Sig: Bytes::new(),
    };
    let slh_dsa_key_update = SlhDsaKeyUpdated {
        validator: account,
        slhDsaVK: key,
        slhDsaSig: sig,
        ed448VK: Bytes::new(),
        ed448Sig: Bytes::new(),
    };
    [
        (
            "ValidatorRegisteredV4::authenticate_slh_dsa",
            registration.authenticate_slh_dsa().map(drop),
        ),
        (
            "ConsensusKeysUpdatedV4::authenticate",
            key_update.authenticate().map(drop),
        ),
        (
            "SlhDsaKeyUpdated::authenticate",
            slh_dsa_key_update.authenticate().map(drop),
        ),
    ]
}

/// Writes an OpenSSL config that activates only the `null` provider, and returns its path.
///
/// It goes to the system temp directory: CI runs the tests from a nextest archive on another
/// machine, where the build-time `CARGO_TARGET_TMPDIR` does not exist.
fn null_provider_config() -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "openssl_failure_is_internal_not_an_invalid_proof-{}.cnf",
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
