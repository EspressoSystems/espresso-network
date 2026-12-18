use std::fmt;

use alloy::signers::local::coins_bip39::{English, Mnemonic};
use anyhow::{Context as _, Result, anyhow, bail};
use clap::Args;
use espresso_keyset::KeySet;
use hotshot_types::{light_client::StateKeyPair, slh_dsa::SlhDsaPrivKey, x25519};

use crate::{BLSKeyPair, BLSPrivKey, StateSignKey};

/// The Espresso node key mnemonic, an alternative to passing the validator's keys individually.
///
/// Distinct from the Ethereum wallet mnemonic `--mnemonic`, which derives the L1 account that
/// signs and pays for transactions. This mnemonic derives the validator's BLS, Schnorr state, x25519
/// and SLH-DSA keys, with the same derivation `espresso-node` performs at startup, so a single
/// mnemonic configures both the node and its on-chain registration.
///
/// Only accepted as a flag or environment variable. Unlike the Ethereum wallet, it is never read
/// from or written to the config file.
#[derive(Args, Clone, Default)]
pub struct EspressoKeyArgs {
    /// BIP-39 mnemonic the validator's Espresso keys are derived from.
    ///
    /// Conflicts with the keys it derives, so that a stale key in the environment cannot
    /// silently replace one of them.
    #[clap(long, env = "ESPRESSO_NODE_KEY_MNEMONIC", hide_env_values = true)]
    pub espresso_mnemonic: Option<String>,

    /// Keyset index to derive from `--espresso-mnemonic`. Defaults to 0.
    #[clap(long, env = "ESPRESSO_NODE_KEY_INDEX", requires = "espresso_mnemonic")]
    pub espresso_key_index: Option<u64>,
}

impl EspressoKeyArgs {
    /// The BLS and Schnorr key pairs, from the mnemonic if one was given, otherwise from the
    /// individual keys. clap keeps the two sources mutually exclusive.
    pub fn resolve_key_pairs(
        &self,
        consensus_private_key: Option<BLSPrivKey>,
        state_private_key: Option<StateSignKey>,
    ) -> Result<(BLSKeyPair, StateKeyPair)> {
        if let Some(keys) = self.key_set()? {
            return Ok((keys.staking.into(), StateKeyPair::from_sign_key(keys.state)));
        }
        let consensus = consensus_private_key
            .context("--consensus-private-key or --espresso-mnemonic is required")?;
        let state =
            state_private_key.context("--state-private-key or --espresso-mnemonic is required")?;
        Ok((consensus.into(), StateKeyPair::from_sign_key(state)))
    }

    /// The x25519 public key, from the mnemonic if one was given, otherwise the individual key.
    /// `None` when neither is available.
    pub fn resolve_x25519_key(
        &self,
        x25519_key: Option<x25519::PublicKey>,
    ) -> Result<Option<x25519::PublicKey>> {
        match self.key_set()? {
            Some(keys) => Ok(Some(keys.x25519.into())),
            None => Ok(x25519_key),
        }
    }

    /// The SLH-DSA private key, from the mnemonic if one was given, otherwise the individual key.
    /// `None` when neither is available.
    pub fn resolve_slh_dsa_key(
        &self,
        slh_dsa_private_key: Option<SlhDsaPrivKey>,
    ) -> Result<Option<SlhDsaPrivKey>> {
        match self.key_set()? {
            Some(keys) => Ok(keys.slh_dsa),
            None => Ok(slh_dsa_private_key),
        }
    }

    /// The keys the mnemonic derives, or `None` if no mnemonic was given.
    fn key_set(&self) -> Result<Option<KeySet>> {
        let Some(phrase) = &self.espresso_mnemonic else {
            return Ok(None);
        };
        if let Some(var) = node_key_override() {
            bail!(
                "{var} is set alongside --espresso-mnemonic. espresso-node gives it precedence \
                 over the mnemonic, so the key registered here would not be the one the node \
                 holds. Pass that key with --consensus-private-key, --state-private-key, \
                 --x25519-key or --slh-dsa-private-key, or unset {var}."
            );
        }
        // The phrase must not reach the error, which is printed to stderr and ends up in shell
        // history, CI logs and journals.
        let mnemonic = Mnemonic::<English>::new_from_phrase(phrase)
            .map_err(|_| anyhow!("--espresso-mnemonic is not a valid BIP-39 mnemonic"))?;
        Ok(Some(KeySet::from_mnemonic(
            mnemonic,
            self.espresso_key_index,
        )?))
    }
}

/// The environment variables `espresso-node` resolves ahead of its mnemonic. staking-cli reads
/// only the mnemonic, so a node configured with both would run a key the CLI never derives.
fn node_key_override() -> Option<&'static str> {
    const OVERRIDES: [&str; 5] = [
        "ESPRESSO_NODE_PRIVATE_STAKING_KEY",
        "ESPRESSO_NODE_PRIVATE_STATE_KEY",
        "ESPRESSO_NODE_PRIVATE_X25519_KEY",
        "ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY",
        "ESPRESSO_NODE_KEY_FILE",
    ];
    OVERRIDES
        .into_iter()
        .find(|var| std::env::var_os(var).is_some_and(|value| !value.is_empty()))
}

impl fmt::Debug for EspressoKeyArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EspressoKeyArgs")
            .field(
                "espresso_mnemonic",
                &self.espresso_mnemonic.as_ref().map(|_| "***"),
            )
            .field("espresso_key_index", &self.espresso_key_index)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use hotshot_types::signature_key::BLSPubKey;

    use super::*;
    use crate::DEV_MNEMONIC;

    fn args(index: Option<u64>) -> EspressoKeyArgs {
        EspressoKeyArgs {
            espresso_mnemonic: Some(DEV_MNEMONIC.into()),
            espresso_key_index: index,
        }
    }

    fn other_keys() -> (BLSPrivKey, StateSignKey) {
        let keys = args(Some(1)).key_set().unwrap().unwrap();
        (keys.staking, keys.state)
    }

    #[test]
    fn no_mnemonic_derives_nothing() {
        assert!(EspressoKeyArgs::default().key_set().unwrap().is_none());
        assert!(
            EspressoKeyArgs::default()
                .resolve_x25519_key(None)
                .unwrap()
                .is_none()
        );
    }

    /// The pairs come from the mnemonic at the requested index. Parity with what
    /// `espresso-node` derives is pinned against `.env` by
    /// `demo::tests::dev_mnemonic_matches_env_demo_keys`, not here.
    #[test]
    fn resolves_from_mnemonic_at_index() {
        let (consensus, state) = args(Some(20)).resolve_key_pairs(None, None).unwrap();
        let keyset = KeySet::from_mnemonic(DEV_MNEMONIC.parse().unwrap(), Some(20)).unwrap();

        assert_eq!(
            BLSPubKey::from(consensus.ver_key()),
            BLSPubKey::from(&keyset.staking)
        );
        assert_eq!(
            state.ver_key(),
            StateKeyPair::from_sign_key(keyset.state).ver_key()
        );
        assert_eq!(
            args(Some(20)).resolve_x25519_key(None).unwrap(),
            Some(keyset.x25519.into())
        );
    }

    #[test]
    fn index_changes_keys() {
        let zero = args(None).resolve_x25519_key(None).unwrap();
        let explicit_zero = args(Some(0)).resolve_x25519_key(None).unwrap();
        let one = args(Some(1)).resolve_x25519_key(None).unwrap();

        assert_eq!(zero, explicit_zero);
        assert_ne!(zero, one);
    }

    /// The SLH-DSA key is the one `espresso-node` derives from the mnemonic at the index.
    #[test]
    fn resolves_slh_dsa_key_from_mnemonic_at_index() {
        let expected = KeySet::from_mnemonic(DEV_MNEMONIC.parse().unwrap(), Some(20))
            .unwrap()
            .slh_dsa;

        let resolved = args(Some(20)).resolve_slh_dsa_key(None).unwrap();

        assert!(resolved.is_some());
        assert_eq!(resolved, expected);
    }

    /// Without an index the SLH-DSA key comes from index 0, and another index gives another key.
    #[test]
    fn slh_dsa_key_index_defaults_to_zero() {
        let index_zero = KeySet::from_mnemonic(DEV_MNEMONIC.parse().unwrap(), Some(0))
            .unwrap()
            .slh_dsa;

        let zero = args(None).resolve_slh_dsa_key(None).unwrap();
        let one = args(Some(1)).resolve_slh_dsa_key(None).unwrap();

        assert!(zero.is_some());
        assert_eq!(zero, index_zero);
        assert_ne!(zero, one);
    }

    /// Without a mnemonic the given SLH-DSA key is returned as it is, and none stays none.
    #[test]
    fn resolves_given_slh_dsa_key_without_mnemonic() {
        let key = SlhDsaPrivKey::generate().unwrap();
        let empty = EspressoKeyArgs::default();

        assert_eq!(
            empty.resolve_slh_dsa_key(Some(key.clone())).unwrap(),
            Some(key)
        );
        assert_eq!(empty.resolve_slh_dsa_key(None).unwrap(), None);
    }

    /// One key alone is not enough, and without a mnemonic the missing one is named.
    #[test]
    fn partial_keys_without_mnemonic_fail() {
        let (consensus, state) = other_keys();
        let empty = EspressoKeyArgs::default();

        assert!(
            empty
                .resolve_key_pairs(Some(consensus), None)
                .unwrap_err()
                .to_string()
                .contains("--state-private-key")
        );
        assert!(
            empty
                .resolve_key_pairs(None, Some(state))
                .unwrap_err()
                .to_string()
                .contains("--consensus-private-key")
        );
    }

    #[test]
    fn invalid_mnemonic_is_not_echoed() {
        let bad = "test test test test test test test test test test test wrongword";
        let err = EspressoKeyArgs {
            espresso_mnemonic: Some(bad.into()),
            espresso_key_index: None,
        }
        .key_set()
        .unwrap_err()
        .to_string();

        assert!(!err.contains("wrongword"), "{err}");
        assert!(err.contains("--espresso-mnemonic"), "{err}");
    }

    #[test]
    fn debug_redacts_mnemonic() {
        let debug = format!("{:?}", args(None));
        assert!(!debug.contains(DEV_MNEMONIC), "{debug}");
        assert!(debug.contains("***"), "{debug}");
    }

    /// The Ed448 key is the one `espresso-node` derives from the mnemonic at the index, index 0
    /// without one, also when a key is passed as well.
    #[test]
    fn resolves_ed448_key_from_mnemonic_at_index() {
        let derived = |index| {
            KeySet::from_mnemonic(DEV_MNEMONIC.parse().unwrap(), Some(index))
                .unwrap()
                .ed448
        };
        let passed = Ed448PrivKey::generate().unwrap();

        let at_20 = args(Some(20)).resolve_ed448_key(None).unwrap();
        let without_index = args(None).resolve_ed448_key(None).unwrap();
        let with_passed = args(Some(20)).resolve_ed448_key(Some(passed)).unwrap();

        assert!(at_20.is_some());
        assert_eq!(at_20, derived(20));
        assert_eq!(without_index, derived(0));
        assert_ne!(without_index, at_20);
        assert_eq!(with_passed, derived(20));
    }

    /// Without a mnemonic the given Ed448 key is returned as it is, and none stays none.
    #[test]
    fn resolves_given_ed448_key_without_mnemonic() {
        let key = Ed448PrivKey::generate().unwrap();
        let empty = EspressoKeyArgs::default();

        assert_eq!(
            empty.resolve_ed448_key(Some(key.clone())).unwrap(),
            Some(key)
        );
        assert_eq!(empty.resolve_ed448_key(None).unwrap(), None);
    }

    /// Both post-quantum key flags, with new keys.
    fn pq_key_flags() -> PqKeyArgs {
        PqKeyArgs {
            slh_dsa_private_key: Some(SlhDsaPrivKey::generate().unwrap()),
            ed448_private_key: Some(Ed448PrivKey::generate().unwrap()),
        }
    }

    /// On V4 the two flags give the keys.
    #[test]
    fn pq_keys_v4_from_flags() {
        let flags = pq_key_flags();

        let resolved = flags
            .resolve(StakeTableContractVersion::V4, &EspressoKeyArgs::default())
            .unwrap();

        assert_eq!(
            resolved,
            Some((
                flags.slh_dsa_private_key.unwrap(),
                flags.ed448_private_key.unwrap()
            ))
        );
    }

    /// On V4 the mnemonic gives both keys, the ones `espresso-node` derives at the index.
    #[test]
    fn pq_keys_v4_from_mnemonic() {
        let keys = KeySet::from_mnemonic(DEV_MNEMONIC.parse().unwrap(), Some(20)).unwrap();

        let resolved = PqKeyArgs::default()
            .resolve(StakeTableContractVersion::V4, &args(Some(20)))
            .unwrap();

        assert_eq!(resolved, Some((keys.slh_dsa.unwrap(), keys.ed448.unwrap())));
    }

    /// On V4 without a key the error names each way to give the keys.
    #[test]
    fn pq_keys_v4_without_keys_fail() {
        let err = PqKeyArgs::default()
            .resolve(StakeTableContractVersion::V4, &EspressoKeyArgs::default())
            .unwrap_err()
            .to_string();

        for flag in [
            "--slh-dsa-private-key",
            "--ed448-private-key",
            "--espresso-mnemonic",
        ] {
            assert!(err.contains(flag), "no {flag} in: {err}");
        }
    }

    /// Before V4 no post-quantum key is sent, also when a mnemonic could derive them.
    #[rstest::rstest]
    fn pq_keys_before_v4_without_flags_are_none(
        #[values(
            StakeTableContractVersion::V1,
            StakeTableContractVersion::V2,
            StakeTableContractVersion::V3
        )]
        version: StakeTableContractVersion,
        #[values(false, true)] with_mnemonic: bool,
    ) {
        let espresso_key_args = if with_mnemonic {
            args(None)
        } else {
            EspressoKeyArgs::default()
        };

        let resolved = PqKeyArgs::default()
            .resolve(version, &espresso_key_args)
            .unwrap();

        assert_eq!(resolved, None);
    }

    /// The post-quantum key flags given to a stake table before V4.
    #[derive(Clone, Copy, Debug)]
    enum PqKeyFlags {
        Both,
        Ed448Only,
    }

    /// Before V4 a post-quantum key flag fails, and the error names the deployed version: the
    /// contract would drop the key without a word.
    #[rstest::rstest]
    fn pq_keys_before_v4_with_flags_fail(
        #[values(
            StakeTableContractVersion::V1,
            StakeTableContractVersion::V2,
            StakeTableContractVersion::V3
        )]
        version: StakeTableContractVersion,
        #[values(PqKeyFlags::Both, PqKeyFlags::Ed448Only)] given: PqKeyFlags,
    ) {
        let mut flags = pq_key_flags();
        if let PqKeyFlags::Ed448Only = given {
            flags.slh_dsa_private_key = None;
        }

        let err = flags
            .resolve(version, &EspressoKeyArgs::default())
            .unwrap_err()
            .to_string();

        assert!(err.contains(&format!("{version:?}")), "{err}");
    }
}
