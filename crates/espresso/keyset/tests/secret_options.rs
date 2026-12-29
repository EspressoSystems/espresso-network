//! The command-line options that carry secrets: `--help` must never show their values.
//!
//! clap prints the value of a set environment variable next to its option in the help text,
//! unless the option hides it. An operator or a container entrypoint that runs `--help` with a
//! key in the environment would otherwise write the key to its logs.

use clap::CommandFactory;
use espresso_keyset::KeySetOptions;

/// The ids of the options whose value is a secret: the mnemonic and every private key.
const SECRET_OPTIONS: [&str; 6] = [
    "MNEMONIC",
    "private_staking_key",
    "private_state_key",
    "private_x25519_key",
    "private_slh_dsa_key",
    "private_ed448_key",
];

/// The ids of the options that read an environment variable but carry no secret.
const PUBLIC_OPTIONS: [&str; 2] = ["index", "KEY_FILE"];

#[test]
fn secret_options_hide_their_environment_values() {
    let command = KeySetOptions::command();
    for id in SECRET_OPTIONS {
        let option = command
            .get_arguments()
            .find(|arg| arg.get_id() == id)
            .unwrap_or_else(|| panic!("there is no option {id}"));

        assert!(
            option.get_env().is_some(),
            "{id} reads no environment variable"
        );
        assert!(
            option.is_hide_env_values_set(),
            "{id} shows the value of its environment variable in --help"
        );
    }
}

/// A new option that reads an environment variable must be classed as secret or public, so a
/// new key cannot leak through `--help` unnoticed.
#[test]
fn every_option_with_an_environment_variable_is_classed() {
    for option in KeySetOptions::command()
        .get_arguments()
        .filter(|arg| arg.get_env().is_some())
    {
        let id = option.get_id().as_str();
        assert!(
            SECRET_OPTIONS.contains(&id) || PUBLIC_OPTIONS.contains(&id),
            "option {id} reads an environment variable: add it to SECRET_OPTIONS or PUBLIC_OPTIONS"
        );
    }
}
