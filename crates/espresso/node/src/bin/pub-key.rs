use anyhow::Context;
use clap::{Parser, ValueEnum};
use derive_more::Display;
use espresso_node::keyset::{KeySet, KeySetOptions};
use hotshot_types::{light_client::StateKeyPair, signature_key::BLSPubKey, x25519};

#[derive(Clone, Copy, Debug, Display, Default, ValueEnum)]
enum Scheme {
    #[default]
    #[display("all")]
    All,
    #[display("bls")]
    Bls,
    #[display("schnorr")]
    Schnorr,
    #[display("x25519")]
    X25519,
    #[display("slh-dsa")]
    SlhDsa,
}

impl Scheme {
    fn print(self, keys: &KeySet) -> anyhow::Result<()> {
        match self {
            Scheme::All => {
                for scheme in [Scheme::Bls, Scheme::Schnorr, Scheme::X25519] {
                    scheme.print(keys)?;
                }
                // The SLH-DSA key is optional until a release supports the signing version.
                if keys.slh_dsa.is_some() {
                    Scheme::SlhDsa.print(keys)?;
                }
            },
            Scheme::Bls => println!("{}", BLSPubKey::from(&keys.staking)),
            Scheme::Schnorr => println!(
                "{}",
                StateKeyPair::from_sign_key(keys.state.clone()).ver_key()
            ),
            Scheme::X25519 => println!(
                "{}",
                x25519::Keypair::from(keys.x25519.clone()).public_key()
            ),
            Scheme::SlhDsa => println!(
                "{}",
                keys.slh_dsa
                    .as_ref()
                    .context("no SLH-DSA key is configured")?
                    .public_key()
            ),
        }

        Ok(())
    }
}

/// Print the public keys for the configured node.
///
/// This command takes the same options/env vars pertaining to private keys as the main node, and
/// prints the public keys corresponding to the configured private keys.
#[derive(Clone, Debug, Parser)]
struct Options {
    #[clap(flatten)]
    key_set: KeySetOptions,

    /// Which key to print.
    #[clap(short, long)]
    scheme: Scheme,
}

fn main() -> anyhow::Result<()> {
    let opt = Options::parse();
    let keys = KeySet::try_from(opt.key_set).context("generating keys")?;
    opt.scheme.print(&keys)?;
    Ok(())
}
