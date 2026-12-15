use std::{env, str::FromStr};

use hotshot_types::{consensus_pub_key::ConsensusPubKey, utils::mnemonic};

pub fn main() {
    let args: Vec<String> = env::args().collect();

    let keys: Vec<_> = args[1..].to_vec();

    println!("\nKeys:\n");

    for key in &keys {
        println!("{key}");
    }

    println!("\nMnemonics:\n");

    for key in keys {
        // A key of either form hashes as its bare key, so a BLS key keeps the name logs give it.
        let mnemonic = mnemonic(ConsensusPubKey::from_str(&key).unwrap());

        println!("{mnemonic}");
    }
}
