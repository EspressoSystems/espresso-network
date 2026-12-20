use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use alloy::signers::local::coins_bip39::{English, Mnemonic};
use anyhow::{Context, bail};
use clap::Parser;
use derivative::Derivative;
use hotshot_types::{
    ed448::Ed448PrivKey,
    light_client::{StateKeyPair, StateSignKey},
    signature_key::{BLSPrivKey, BLSPubKey},
    slh_dsa::{ConsensusParameterSet, ParameterSet, SlhDsaPrivKey},
    traits::signature_key::SignatureKey,
    x25519,
};
use tagged_base64::TaggedBase64;
use versions::{SLH_DSA_VERSION, Version};
use zeroize::Zeroizing;

/// Keys can be specified in one of three ways:
/// * A mnemonic phrase
/// * A path to a key file
/// * Individual private keys set via environment variable
///
/// Note that the third option always takes precedence, but if not all keys are specified explicitly
/// in this way, one of the first two options may be used to generate the remaining keys.
#[derive(Clone, Derivative, Parser)]
#[derivative(Debug)]
pub struct KeySetOptions {
    /// Mnemonic phrase used to generate keys.
    #[clap(
        long,
        name = "MNEMONIC",
        env = "ESPRESSO_NODE_KEY_MNEMONIC",
        conflicts_with = "KEY_FILE"
    )]
    #[derivative(Debug = "ignore")]
    pub mnemonic: Option<Mnemonic<English>>,

    /// Optional index to enable generating multiple keysets from the same mnemonic.
    #[clap(long, env = "ESPRESSO_NODE_KEY_INDEX", requires = "MNEMONIC")]
    pub index: Option<u64>,

    /// Path to file containing private keys.
    ///
    /// The file should follow the .env format, with keys:
    /// * ESPRESSO_NODE_PRIVATE_STAKING_KEY
    /// * ESPRESSO_NODE_PRIVATE_STATE_KEY
    /// * ESPRESSO_NODE_PRIVATE_X25519_KEY (optional)
    /// * ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY (optional)
    /// * ESPRESSO_NODE_PRIVATE_ED448_KEY (optional)
    ///
    /// Appropriate key files can be generated with the `keygen` utility program.
    #[clap(
        long,
        name = "KEY_FILE",
        env = "ESPRESSO_NODE_KEY_FILE",
        conflicts_with = "MNEMONIC"
    )]
    pub key_file: Option<PathBuf>,

    /// Private staking key.
    ///
    /// This can be used as an alternative to MNEMONIC or KEY_FILE.
    #[clap(
        long,
        env = "ESPRESSO_NODE_PRIVATE_STAKING_KEY",
        conflicts_with = "KEY_FILE"
    )]
    #[derivative(Debug = "ignore")]
    pub private_staking_key: Option<TaggedBase64>,

    /// Private state signing key.
    ///
    /// This can be used as an alternative to MNEMONIC or KEY_FILE.
    #[clap(
        long,
        env = "ESPRESSO_NODE_PRIVATE_STATE_KEY",
        conflicts_with = "KEY_FILE"
    )]
    #[derivative(Debug = "ignore")]
    pub private_state_key: Option<TaggedBase64>,

    /// Private x25519 key.
    ///
    /// This can be used as an alternative to MNEMONIC or KEY_FILE.
    #[clap(
        long,
        env = "ESPRESSO_NODE_PRIVATE_X25519_KEY",
        conflicts_with = "KEY_FILE"
    )]
    #[derivative(Debug = "ignore")]
    pub private_x25519_key: Option<TaggedBase64>,

    /// Private SLH-DSA key, the post-quantum consensus key.
    ///
    /// This can be used as an alternative to MNEMONIC or KEY_FILE.
    #[clap(
        long,
        env = "ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY",
        conflicts_with = "KEY_FILE"
    )]
    #[derivative(Debug = "ignore")]
    pub private_slh_dsa_key: Option<TaggedBase64>,

    /// Private Ed448 key, the classical half of the post-quantum consensus key.
    ///
    /// This can be used as an alternative to MNEMONIC or KEY_FILE.
    #[clap(
        long,
        env = "ESPRESSO_NODE_PRIVATE_ED448_KEY",
        conflicts_with = "KEY_FILE"
    )]
    #[derivative(Debug = "ignore")]
    pub private_ed448_key: Option<TaggedBase64>,
}

#[derive(Clone, Derivative)]
#[derivative(Debug)]
pub struct KeySet {
    #[derivative(Debug = "ignore")]
    pub staking: BLSPrivKey,
    #[derivative(Debug = "ignore")]
    pub state: StateSignKey,
    #[derivative(Debug = "ignore")]
    pub x25519: x25519::SecretKey,
    /// The SLH-DSA secret, if one was configured or derived.
    #[derivative(Debug = "ignore")]
    pub slh_dsa: Option<SlhDsaPrivKey>,
    /// The Ed448 secret, if one was configured or derived.
    #[derivative(Debug = "ignore")]
    pub ed448: Option<Ed448PrivKey>,
}

/// The keys as configured: what the flags give, a mnemonic derives or a key file holds. Unlike
/// [`KeySet`], a missing x25519 key stays missing, so a caller that registers keys can refuse to
/// go on instead of registering a key the node does not keep.
#[derive(Clone, Derivative)]
#[derivative(Debug)]
pub struct ConfiguredKeys {
    #[derivative(Debug = "ignore")]
    pub staking: BLSPrivKey,
    #[derivative(Debug = "ignore")]
    pub state: StateSignKey,
    #[derivative(Debug = "ignore")]
    pub x25519: Option<x25519::SecretKey>,
    #[derivative(Debug = "ignore")]
    pub slh_dsa: Option<SlhDsaPrivKey>,
    #[derivative(Debug = "ignore")]
    pub ed448: Option<Ed448PrivKey>,
}

/// Whether a node built with `max_supported` as its highest protocol version must have an SLH-DSA
/// secret to start.
pub fn slh_dsa_secret_required(max_supported: Version) -> bool {
    max_supported >= SLH_DSA_VERSION
}

impl KeySet {
    /// Checks that a node built with `max_supported` as its highest protocol version may start
    /// with this key set: without an SLH-DSA secret it warns, and from the release that supports
    /// the signing version it fails.
    pub fn check_slh_dsa_secret(&self, max_supported: Version) -> anyhow::Result<()> {
        if self.slh_dsa.is_some() {
            return Ok(());
        }
        if slh_dsa_secret_required(max_supported) {
            bail!(
                "no SLH-DSA key provided: set ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY, add it to the \
                 key file, or use a mnemonic"
            );
        }
        tracing::warn!(
            "No SLH-DSA key is configured. No action is needed yet: a later release, which runs \
             protocol {SLH_DSA_VERSION}, will need one (ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY, the \
             key file entry, or a mnemonic)."
        );
        Ok(())
    }

    /// Checks that a node built with `max_supported` as its highest protocol version may start
    /// with this key set: without an Ed448 secret it warns, and from the release that needs the
    /// SLH-DSA secret it fails, since the two secrets sign together.
    pub fn check_ed448_secret(&self, max_supported: Version) -> anyhow::Result<()> {
        if self.ed448.is_some() {
            return Ok(());
        }
        if slh_dsa_secret_required(max_supported) {
            bail!(
                "no Ed448 key provided: set ESPRESSO_NODE_PRIVATE_ED448_KEY, add it to the key \
                 file, or use a mnemonic"
            );
        }
        tracing::warn!(
            "No Ed448 key is configured. No action is needed yet: a later release, which runs \
             protocol {SLH_DSA_VERSION}, will need one (ESPRESSO_NODE_PRIVATE_ED448_KEY, the key \
             file entry, or a mnemonic)."
        );
        Ok(())
    }

    /// Derive a keyset from a mnemonic, at `index` or 0.
    pub fn from_mnemonic(mnemonic: Mnemonic<English>, index: Option<u64>) -> anyhow::Result<Self> {
        ConfiguredKeys::from_mnemonic(mnemonic, index)?.into_key_set_or_random_x25519()
    }
}

impl ConfiguredKeys {
    /// The keys a mnemonic derives at `index` or 0. A mnemonic derives every key.
    pub fn from_mnemonic(mnemonic: Mnemonic<English>, index: Option<u64>) -> anyhow::Result<Self> {
        Self::try_from(KeySetOptions {
            mnemonic: Some(mnemonic),
            index,
            key_file: None,
            private_staking_key: None,
            private_state_key: None,
            private_x25519_key: None,
            private_slh_dsa_key: None,
            private_ed448_key: None,
        })
    }

    /// The keys a key file holds, read as `espresso-node` reads it.
    pub fn from_key_file(path: &Path) -> anyhow::Result<Self> {
        Self::try_from(KeySetOptions {
            mnemonic: None,
            index: None,
            key_file: Some(path.to_path_buf()),
            private_staking_key: None,
            private_state_key: None,
            private_x25519_key: None,
            private_slh_dsa_key: None,
            private_ed448_key: None,
        })
    }

    /// The key set a node starts with: a missing x25519 key is replaced by a random one, which
    /// changes at every start. Only a node may take this step: a key registered on L1 must be one
    /// the node keeps.
    pub fn into_key_set_or_random_x25519(self) -> anyhow::Result<KeySet> {
        // TODO: remove this fallback once the network upgrades to NEW_PROTOCOL_VERSION and x25519
        // keys become required. For now, generate a random key so existing deployments without an
        // x25519 key configured can still start.
        let x25519 = match self.x25519 {
            Some(key) => key,
            None => {
                tracing::warn!(
                    "No x25519 key provided, generating a random ephemeral key. A persistent key \
                     (via ESPRESSO_NODE_PRIVATE_X25519_KEY or mnemonic) will be required for the \
                     Cliquenet protocol upgrade."
                );
                x25519::Keypair::generate()
                    .context("generating random x25519 key")?
                    .secret_key()
            },
        };
        Ok(KeySet {
            staking: self.staking,
            state: self.state,
            x25519,
            slh_dsa: self.slh_dsa,
            ed448: self.ed448,
        })
    }
}

impl TryFrom<KeySetOptions> for KeySet {
    type Error = anyhow::Error;

    fn try_from(opt: KeySetOptions) -> Result<Self, Self::Error> {
        ConfiguredKeys::try_from(opt)?.into_key_set_or_random_x25519()
    }
}

impl TryFrom<KeySetOptions> for ConfiguredKeys {
    type Error = anyhow::Error;

    fn try_from(opt: KeySetOptions) -> Result<Self, Self::Error> {
        // If any of the keys are set explicitly, those take precedence.
        let mut staking = opt
            .private_staking_key
            .map(BLSPrivKey::try_from)
            .transpose()
            .context("parsing private staking key")?;
        let mut state = opt
            .private_state_key
            .map(StateSignKey::try_from)
            .transpose()
            .context("parsing private state key")?;
        let mut x25519 = opt
            .private_x25519_key
            .map(x25519::SecretKey::try_from)
            .transpose()
            .context("parsing private x25519 key")?;
        let mut slh_dsa = opt
            .private_slh_dsa_key
            .as_ref()
            .map(SlhDsaPrivKey::try_from)
            .transpose()
            .context("parsing private SLH-DSA key")?;
        let mut ed448 = opt
            .private_ed448_key
            .as_ref()
            .map(Ed448PrivKey::try_from)
            .transpose()
            .context("parsing private Ed448 key")?;

        // If provided, a mnemonic or key file can be used to fill in missing keys.
        if let Some(mnemonic) = opt.mnemonic {
            let entropy = mnemonic.to_seed(None).context("invalid mnemonic")?;
            let index = opt.index.unwrap_or_default();
            if staking.is_none() {
                let seed = blake3::derive_key("espresso staking key", &entropy[..]);
                staking = Some(
                    BLSPubKey::generated_from_seed_indexed(seed, index)
                        .1
                        .bls()
                        .clone(),
                );
            }
            if state.is_none() {
                let seed = blake3::derive_key("espresso state key", &entropy[..]);
                state = Some(
                    StateKeyPair::generate_from_seed_indexed(seed, index)
                        .0
                        .sign_key(),
                );
            }
            if x25519.is_none() {
                let seed = blake3::derive_key("espresso x25519 key", &entropy[..]);
                x25519 = Some(
                    x25519::Keypair::generated_from_seed_indexed(seed, index)
                        .context("generating x25519 key from mnemonic")?
                        .secret_key(),
                );
            }
            if slh_dsa.is_none() {
                slh_dsa = Some(slh_dsa_key_from_mnemonic(&entropy[..], index)?);
            }
            if ed448.is_none() {
                ed448 = Some(ed448_key_from_mnemonic(&entropy[..], index)?);
            }
        } else if let Some(path) = &opt.key_file {
            let vars = read_key_file(path)?;
            if staking.is_none() {
                staking = Some(read_from_key_file(
                    &vars,
                    "ESPRESSO_NODE_PRIVATE_STAKING_KEY",
                )?);
            }
            if state.is_none() {
                state = Some(read_from_key_file(
                    &vars,
                    "ESPRESSO_NODE_PRIVATE_STATE_KEY",
                )?);
            }
            // Tolerate a missing x25519 key (it stays missing; only a node replaces it with a
            // random one) but still fail on a malformed one.
            if x25519.is_none()
                && let Some(raw) = lookup_key_file_var(&vars, "ESPRESSO_NODE_PRIVATE_X25519_KEY")
            {
                x25519 = Some(
                    TaggedBase64::parse(raw)
                        .and_then(|tb64| tb64.try_into())
                        .context("key file has malformed ESPRESSO_NODE_PRIVATE_X25519_KEY")?,
                );
            }
            if slh_dsa.is_none()
                && let Some(raw) = lookup_key_file_var(&vars, "ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY")
            {
                slh_dsa = Some(
                    parse_slh_dsa_key(raw)
                        .context("key file has malformed ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY")?,
                );
            }
            if ed448.is_none()
                && let Some(raw) = lookup_key_file_var(&vars, "ESPRESSO_NODE_PRIVATE_ED448_KEY")
            {
                ed448 = Some(
                    parse_ed448_key(raw)
                        .context("key file has malformed ESPRESSO_NODE_PRIVATE_ED448_KEY")?,
                );
            }
        }

        let (Some(staking), Some(state)) = (staking, state) else {
            bail!("neither mnemonic, key file nor full set of private keys was provided")
        };

        Ok(Self {
            staking,
            state,
            x25519,
            slh_dsa,
            ed448,
        })
    }
}

/// The entries of a key file. A line that does not parse may hold a private key, and the error is
/// printed, so the error says where the line is but not what it holds. The `.env` parser's own
/// error quotes the line, and after an unclosed quote the rest of the file.
fn read_key_file(path: &Path) -> anyhow::Result<HashMap<String, String>> {
    let mut vars = HashMap::new();
    let mut last_key = None;
    for entry in dotenvy::from_path_iter(path).context("reading key file")? {
        match entry {
            Ok((key, value)) => {
                last_key = Some(key.clone());
                vars.insert(key, value);
            },
            Err(dotenvy::Error::LineParse(..)) => {
                let place = match &last_key {
                    Some(key) => format!("after the entry {key}"),
                    None => "before the first entry".to_string(),
                };
                bail!(
                    "reading key file: a line {place} does not parse, for example an unclosed \
                     quote or a space in a value. Its text is not shown, since it may hold a \
                     private key."
                );
            },
            Err(err) => return Err(anyhow::Error::new(err).context("reading key file")),
        }
    }
    Ok(vars)
}

fn read_from_key_file<
    T: TryFrom<TaggedBase64, Error: Send + Sync + std::error::Error + 'static>,
>(
    vars: &HashMap<String, String>,
    key: &str,
) -> anyhow::Result<T> {
    let val = lookup_key_file_var(vars, key).context(format!("key file missing {key}"))?;
    TaggedBase64::parse(val)
        .context(format!("key file has malformed {key}"))?
        .try_into()
        .context(format!("key file has malformed {key}"))
}

/// The SLH-DSA secret that a mnemonic's `entropy` gives at `index`.
///
/// Registered public keys come from this derivation, so it must never change.
fn slh_dsa_key_from_mnemonic(entropy: &[u8], index: u64) -> anyhow::Result<SlhDsaPrivKey> {
    let seed = blake3::derive_key("espresso slh-dsa key", entropy);
    let mut key_seed = vec![0; ConsensusParameterSet::SEED_LEN];
    blake3::Hasher::new()
        .update(&seed)
        .update(&index.to_le_bytes())
        .finalize_xof()
        .fill(&mut key_seed);
    SlhDsaPrivKey::from_seed(&key_seed).context("generating SLH-DSA key from mnemonic")
}

fn parse_slh_dsa_key(raw: &str) -> anyhow::Result<SlhDsaPrivKey> {
    Ok(SlhDsaPrivKey::try_from(&TaggedBase64::parse(raw)?)?)
}

/// The Ed448 secret that a mnemonic's `entropy` gives at `index`: the 57 bytes that RFC 8032 calls
/// the private key.
///
/// Registered public keys come from this derivation, so it must never change.
fn ed448_key_from_mnemonic(entropy: &[u8], index: u64) -> anyhow::Result<Ed448PrivKey> {
    let seed = Zeroizing::new(blake3::derive_key("espresso ed448 key", entropy));
    let mut secret = Zeroizing::new([0; Ed448PrivKey::LEN]);
    blake3::Hasher::new()
        .update(&*seed)
        .update(&index.to_le_bytes())
        .finalize_xof()
        .fill(&mut *secret);
    Ed448PrivKey::try_from(&secret[..]).context("generating Ed448 key from mnemonic")
}

fn parse_ed448_key(raw: &str) -> anyhow::Result<Ed448PrivKey> {
    Ok(Ed448PrivKey::try_from(&TaggedBase64::parse(raw)?)?)
}

/// Look up a key file variable by new name, falling back to the deprecated
/// `ESPRESSO_SEQUENCER_` prefix if the new name is not found.
fn lookup_key_file_var<'a>(vars: &'a HashMap<String, String>, key: &str) -> Option<&'a String> {
    vars.get(key).or_else(|| {
        let legacy = key.replacen("ESPRESSO_NODE_", "ESPRESSO_SEQUENCER_", 1);
        vars.get(&legacy).inspect(|_| {
            tracing::warn!("Key file uses deprecated {legacy}, please rename to {key}");
        })
    })
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    /// The keys of a fixed mnemonic, which every version of `coins_bip39` can read.
    fn generate_keys() -> KeySet {
        let phrase = "test test test test test test test test test test test junk";
        KeySet::from_mnemonic(Mnemonic::new_from_phrase(phrase).unwrap(), None).unwrap()
    }

    /// The public staking, state and x25519 keys of `keys`.
    fn public_keys(keys: &KeySet) -> [String; 3] {
        [
            BLSPubKey::from(&keys.staking).to_string(),
            StateKeyPair::from_sign_key(keys.state.clone())
                .ver_key()
                .to_string(),
            x25519::Keypair::from(&keys.x25519).public_key().to_string(),
        ]
    }

    /// A mnemonic yields the same keys whatever version of `coins_bip39` reads it.
    #[test]
    fn keys_from_a_mnemonic_are_pinned() {
        let phrase = "test test test test test test test test test test test junk";
        for (index, expected) in [(
                0,
                [
                    "BLS_VER_KEY~j5hdedRSwWoc21z7g4s6lWGQMmge0WDWadZDGi_E3R05_PN8RXfbA_pEPBAPLYNWhN9oIczsMCuYcTFT7F6ZAA34TOE8UM_vtHUAVOn-BFIf4b_1cNhO0lzn14IuAikuJ9-jCbpPTpmlniC5nGBzuDzUIeBbxzvPYfVW_0P-vKg9",
                    "SCHNORR_VER_KEY~q9OHhk4fZHeTxCFz9JXPLeGQ1enoqOMvAfC-uFRulgnTldjZCMzdR70k7AaWJfZKtxKlaqCJ5cmb1YrtHNbwLms",
                    "X25519_PK~as2lEzqi9IfpaZNDYw9HqMk9YeG97kWxemJ5WwqWx3oi",
                ],
            ), (
                7,
                [
                    "BLS_VER_KEY~rFTffh4DDCn0NQCAIk0hQKbhf_al7412Dx7BkrVWUCogjDAEDCQt6Jhx4WKWYawegbbJERPPDpsZqciT_UHcDoj8s9bR7IJuLMM5hbFuKYAsUlwZOeGY_SIN19tbKWkIeB9Vb1b71_zxyDE7vGew7A5-qbiLCz5gkbXrZkdGUKV1",
                    "SCHNORR_VER_KEY~kCT1CXu8xICPUSHbPjUWdth7qLlkUMlV26lKUrbszwdw6PL22hYSsegzR70A8NfYN-eyv7kiL_4ZAo48m2pTDuw",
                    "X25519_PK~XfZTX9r12OUcrgP2rhlNkNtpRFfTr2tM2UFpABPuEheF",
                ],
            )] {
            let mnemonic = Mnemonic::new_from_phrase(phrase).unwrap();
            let keys = KeySet::from_mnemonic(mnemonic, Some(index)).unwrap();
            assert_eq!(public_keys(&keys), expected.map(String::from), "index {index}");
        }
    }

    fn staking_tb64(keys: &KeySet) -> TaggedBase64 {
        keys.staking.to_tagged_base64().unwrap()
    }

    fn state_tb64(keys: &KeySet) -> TaggedBase64 {
        StateKeyPair::from_sign_key(keys.state.clone())
            .sign_key_ref()
            .to_tagged_base64()
            .unwrap()
    }

    fn x25519_tb64(keys: &KeySet) -> TaggedBase64 {
        TaggedBase64::try_from(keys.x25519.clone()).unwrap()
    }

    fn write_key_file(lines: &[String]) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        for line in lines {
            writeln!(f, "{line}").unwrap();
        }
        f
    }

    #[test]
    fn env_vars_without_x25519_succeeds() {
        let keys = generate_keys();
        let opts = KeySetOptions {
            mnemonic: None,
            index: None,
            key_file: None,
            private_staking_key: Some(staking_tb64(&keys)),
            private_state_key: Some(state_tb64(&keys)),
            private_x25519_key: None,
            private_slh_dsa_key: None,
            private_ed448_key: None,
        };
        KeySet::try_from(opts).unwrap();
    }

    #[test]
    fn env_vars_with_x25519_uses_provided() {
        let keys = generate_keys();
        let opts = KeySetOptions {
            mnemonic: None,
            index: None,
            key_file: None,
            private_staking_key: Some(staking_tb64(&keys)),
            private_state_key: Some(state_tb64(&keys)),
            private_x25519_key: Some(x25519_tb64(&keys)),
            private_slh_dsa_key: None,
            private_ed448_key: None,
        };
        let result = KeySet::try_from(opts).unwrap();
        assert_eq!(result.x25519, keys.x25519);
    }

    #[test]
    fn key_file_without_x25519_succeeds() {
        let keys = generate_keys();
        let f = write_key_file(&[
            format!("ESPRESSO_NODE_PRIVATE_STAKING_KEY={}", staking_tb64(&keys)),
            format!("ESPRESSO_NODE_PRIVATE_STATE_KEY={}", state_tb64(&keys)),
        ]);
        let opts = KeySetOptions {
            mnemonic: None,
            index: None,
            key_file: Some(f.path().to_path_buf()),
            private_staking_key: None,
            private_state_key: None,
            private_x25519_key: None,
            private_slh_dsa_key: None,
            private_ed448_key: None,
        };
        KeySet::try_from(opts).unwrap();
    }

    #[test]
    fn key_file_with_x25519_uses_provided() {
        let keys = generate_keys();
        let f = write_key_file(&[
            format!("ESPRESSO_NODE_PRIVATE_STAKING_KEY={}", staking_tb64(&keys)),
            format!("ESPRESSO_NODE_PRIVATE_STATE_KEY={}", state_tb64(&keys)),
            format!("ESPRESSO_NODE_PRIVATE_X25519_KEY={}", x25519_tb64(&keys)),
        ]);
        let opts = KeySetOptions {
            mnemonic: None,
            index: None,
            key_file: Some(f.path().to_path_buf()),
            private_staking_key: None,
            private_state_key: None,
            private_x25519_key: None,
            private_slh_dsa_key: None,
            private_ed448_key: None,
        };
        let result = KeySet::try_from(opts).unwrap();
        assert_eq!(result.x25519, keys.x25519);
    }

    #[test]
    fn key_file_with_malformed_x25519_fails() {
        let keys = generate_keys();
        let f = write_key_file(&[
            format!("ESPRESSO_NODE_PRIVATE_STAKING_KEY={}", staking_tb64(&keys)),
            format!("ESPRESSO_NODE_PRIVATE_STATE_KEY={}", state_tb64(&keys)),
            "ESPRESSO_NODE_PRIVATE_X25519_KEY=not-a-valid-key".to_string(),
        ]);
        let opts = KeySetOptions {
            mnemonic: None,
            index: None,
            key_file: Some(f.path().to_path_buf()),
            private_staking_key: None,
            private_state_key: None,
            private_x25519_key: None,
            private_slh_dsa_key: None,
            private_ed448_key: None,
        };
        assert!(
            KeySet::try_from(opts)
                .unwrap_err()
                .to_string()
                .contains("malformed")
        );
    }

    #[test]
    fn key_file_with_legacy_sequencer_names() {
        let keys = generate_keys();
        let f = write_key_file(&[
            format!(
                "ESPRESSO_SEQUENCER_PRIVATE_STAKING_KEY={}",
                staking_tb64(&keys)
            ),
            format!("ESPRESSO_SEQUENCER_PRIVATE_STATE_KEY={}", state_tb64(&keys)),
            format!(
                "ESPRESSO_SEQUENCER_PRIVATE_X25519_KEY={}",
                x25519_tb64(&keys)
            ),
        ]);
        let opts = KeySetOptions {
            mnemonic: None,
            index: None,
            key_file: Some(f.path().to_path_buf()),
            private_staking_key: None,
            private_state_key: None,
            private_x25519_key: None,
            private_slh_dsa_key: None,
            private_ed448_key: None,
        };
        let result = KeySet::try_from(opts).unwrap();
        assert_eq!(result.staking, keys.staking);
        assert_eq!(result.x25519, keys.x25519);
    }
}
