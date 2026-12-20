# Espresso staking CLI

WARNING: This CLI is intended for testing as well as validator registrations purposes only. Stakers should use the
staking UI:

- decaf testnet staking UI: https://stake.decaf.espresso.network/
- mainnet staking UI: https://stake.espresso.network/

This CLI helps users interact with the Espresso staking contract, either as a delegator or a node operator.

Contracts:

- Decaf stake table (on Sepolia):
  [0x40304fbe94d5e7d1492dd90c53a2d63e8506a037](https://sepolia.etherscan.io/address/0x40304fbe94d5e7d1492dd90c53a2d63e8506a037)
- Mainnet stake table:
  [0xCeF474D372B5b09dEfe2aF187bf17338Dc704451](https://etherscan.io/address/0xcef474d372b5b09defe2af187bf17338dc704451)

<!-- markdown-toc start - Don't edit this section. Run M-x markdown-toc-refresh-toc -->

**Table of Contents**

- [Espresso staking CLI](#espresso-staking-cli)
  - [Getting Started](#getting-started)
    - [Overview](#overview)
    - [Choose your type of wallet (mnemonic, private key, or Ledger)](#choose-your-type-of-wallet-mnemonic-private-key-or-ledger)
    - [Initialize the configuration file (optional)](#initialize-the-configuration-file-optional)
    - [Managing multiple network configurations](#managing-multiple-network-configurations)
    - [Using a network without a config file](#using-a-network-without-a-config-file)
    - [Inspect the configuration](#inspect-the-configuration)
    - [View the stake table](#view-the-stake-table)
    - [Look up one address](#look-up-one-address)
  - [Calldata Export (for Multisig Wallets)](#calldata-export-for-multisig-wallets)
    - [Calldata Simulation](#calldata-simulation)
  - [Delegators (or stakers)](#delegators-or-stakers)
    - [Delegating](#delegating)
    - [Undelegating](#undelegating)
    - [Recovering funds after a validator exit](#recovering-funds-after-a-validator-exit)
    - [Claiming staking rewards](#claiming-staking-rewards)
  - [Node operators](#node-operators)
    - [Supplying the Espresso keys](#supplying-the-espresso-keys)
    - [Registering a validator](#registering-a-validator)
      - [Validator Metadata](#validator-metadata)
      - [Registration Command](#registration-command)
    - [Updating your commission](#updating-your-commission)
    - [Updating your metadata URL](#updating-your-metadata-url)
      - [Metadata JSON Schema (for custom hosting)](#metadata-json-schema-for-custom-hosting)
    - [De-registering your validator](#de-registering-your-validator)
    - [Rotating your consensus keys](#rotating-your-consensus-keys)
    - [Configuring networking (x25519 key and p2p address)](#configuring-networking-x25519-key-and-p2p-address)
    - [Exporting Node Signatures](#exporting-node-signatures)
    - [Demo Commands](#demo-commands)

<!-- markdown-toc end -->

To run the staking-cli using Docker:

```bash
docker run -it ghcr.io/espressosystems/espresso-network/staking-cli:main staking-cli --help
```

To build and run from source:

```bash
cargo run --bin staking-cli -p staking-cli -- --help
```

For brevity what follows assumes the `staking-cli` binary is in the `PATH` (or aliased to the Docker command).

To show help for a command run `staking-cli COMMAND --help`, for example `staking-cli delegate --help`.

If you run into any problems please open an issue on https://github.com/EspressoSystems/espresso-network and include the
full output of `staking-cli version` in your report.

To build tools that interact with the stake table contract the ABI can be found at
[../contracts/artifacts/abi/StakeTable.json](../contracts/artifacts/abi/StakeTable.json).

## Getting Started

### Overview

You can get help for the CLI by running:

```bash
staking-cli --help
```

Which will show all the available commands and options shared by commands:

```text
A CLI to interact with the Espresso stake table contract

Usage: staking-cli [OPTIONS] [COMMAND]

Commands:
  version                 Display version information of the staking-cli
  config                  Display the current configuration
  init                    Initialize the config file with deployment and wallet info
  purge                   Remove the config file
  stake-table             Show the stake table in the Espresso stake table contract
  stake-table-entry       Show everything the stake table contract knows about one address
  account                 Print the signer account address
  register-validator      Register to become a validator
  update-consensus-keys   Update a validators Espresso consensus signing keys
  update-slh-dsa-key      Set or replace a validator's SLH-DSA key and Ed448 key. Needs a V4 stake table
  deregister-validator    Deregister a validator
  update-commission       Update validator commission rate
  update-metadata-uri     Update validator metadata URL
  update-network-config   Set x25519 key and p2p address for a validator
  update-x25519-key       Set x25519 encryption key for a validator
  update-p2p-addr         Update p2p address for a validator
  approve                 Approve stake table contract to move tokens
  delegate                Delegate funds to a validator
  undelegate              Initiate a withdrawal of delegated funds from a validator
  claim-withdrawal        Claim withdrawal after an undelegation
  claim-validator-exit    Claim withdrawal after validator exit
  claim-rewards           Claim staking rewards
  unclaimed-rewards       Check unclaimed staking rewards
  token-balance           Check ESP token balance
  token-allowance         Check ESP token allowance of stake table contract
  transfer                Transfer ESP tokens
  demo                    Demo commands for testing and development
  export-node-signatures  Export validator node signatures for address validation
  preview-metadata        Preview metadata from a URL without registering
  help                    Print this message or the help of the given subcommand(s)

Options:
  -c, --config <CONFIG_PATH>
          Config file

      --no-config
          Skip loading the config file (takes precedence over -c)

      --rpc-url <RPC_URL>
          L1 Ethereum RPC

          [env: L1_PROVIDER=]

      --token-address [<TOKEN_ADDRESS>]
          [DEPRECATED] Deployed ESP token contract address.

          [DEPRECATED] This is fetched from the stake table contract now.

          [env: ESP_TOKEN_CONTRACT_ADDRESS=]

      --stake-table-address <STAKE_TABLE_ADDRESS>
          Deployed stake table contract address

          [env: STAKE_TABLE_ADDRESS=]

      --network <NETWORK>
          Use the built-in configuration for a network, without needing a config file.

          Conflicts with the config file: pass `--no-config` to use the built-in defaults instead of an existing file. Other flags and environment variables take precedence, so an RPC that is down can still be replaced with `--rpc-url`. The stake table address is not overridable, since a different address is a different network.

          [possible values: mainnet, decaf, local]

      --espresso-url [<ESPRESSO_URL>]
          Espresso sequencer API URL for reward claims

          [env: ESPRESSO_URL=]

      --mnemonic [<MNEMONIC>]
          The mnemonic to use when deriving the key

          [env: MNEMONIC=]

      --private-key [<PRIVATE_KEY>]
          Raw private key (hex-encoded with or without 0x prefix)

          [env: PRIVATE_KEY=]

      --account-index [<ACCOUNT_INDEX>]
          The mnemonic account index to use when deriving the key

          [env: ACCOUNT_INDEX=]

      --ledger <LEDGER>
          Use a ledger device to sign transactions.

          NOTE: ledger must be unlocked, Ethereum app open and blind signing must be enabled in the Ethereum app settings.

          [env: USE_LEDGER=]
          [possible values: true, false]

      --export-calldata
          Export calldata for multisig wallets instead of sending transaction

          [env: EXPORT_CALLDATA=]

      --sender-address [<SENDER_ADDRESS>]
          Sender address for calldata export (required for simulation)

          [env: SENDER_ADDRESS=]

      --skip-simulation
          Skip eth_call validation when exporting calldata

          [env: SKIP_SIMULATION=]

      --output <OUTPUT>
          Output file path. If not specified, outputs to stdout

      --format <FORMAT>
          Output format

          [possible values: safe, json, toml]

      --backtrace-mode <BACKTRACE_MODE>
          [env: RUST_LOG_FORMAT=]
          [possible values: full, compact, json]

  -h, --help
          Print help (see a summary with '-h')

  -V, --version
          Print version
```

or by passing `--help` to a command, for example `delegate`:

```bash
staking-cli delegate --help
```

which will show the options specific to the command:

```text
Delegate funds to a validator

Usage: staking-cli delegate --validator-address <VALIDATOR_ADDRESS> --amount <AMOUNT>

Options:
    --validator-address <VALIDATOR_ADDRESS>
    --amount <AMOUNT>
-h, --help                                   Print help
```

### Choose your type of wallet (mnemonic, private key, or Ledger)

This section is about the **Ethereum** wallet, which signs and pays for transactions. The validator's Espresso keys are
separate; see [Supplying the Espresso keys](#supplying-the-espresso-keys).

**Security** Utmost care must be taken to avoid leaking the Ethereum private key used for staking or registering
validators. There is currently no built-in key rotation feature for Ethereum keys.

First, determine which signing method you would like to use:

1. **Ledger hardware wallet** - (recommended) sign transactions with a Ledger device
1. **Mnemonic phrase** - derive keys from a BIP-39 mnemonic with account index
1. **Private key** - use a raw hex-encoded private key directly

**Security recommendations:** For managing significant funds on mainnet, we recommend using a hardware wallet (Ledger)
for extra security. Hardware wallets keep your private keys isolated from your computer, offering some protection
against malware and phishing attacks. If you need support for other hardware signers, please open an issue at
https://github.com/EspressoSystems/espresso-network.

For mnemonics and private keys, to avoid passing secrets on the command line, use environment variables:

- `MNEMONIC` for mnemonic phrase
- `PRIVATE_KEY` for raw private key

If using a ledger or mnemonic and you don't know which account index to use, you can find it by running:

```bash
staking-cli --mnemonic MNEMONIC --account-index 0 account
staking-cli --mnemonic MNEMONIC --account-index 1 account
# etc, or
staking-cli --ledger --account-index 0 account
staking-cli --ledger --account-index 1 account
# etc
```

Repeat with different indices until you find the address you want to use.

If using a private key, ensure PRIVATE_KEY env var is set

```bash
staking-cli account
```

Note that for ledger signing to work

1. the ledger needs to be unlocked,
1. the Ethereum app needs to be open,
1. blind signing needs to be enabled in the Ethereum app settings on the ledger.

### Initialize the configuration file (optional)

Once you've identified your desired account index (here 2), initialize a configuration file:

```bash
# For mainnet
staking-cli init --network mainnet --mnemonic MNEMONIC --account-index 2
# For decaf testnet
staking-cli init --network decaf --mnemonic MNEMONIC --account-index 2
# For local development
staking-cli init --network local --mnemonic MNEMONIC --account-index 2

# With ledger
staking-cli init --network mainnet --ledger --account-index 2
# With private key
staking-cli init --network mainnet --private-key 0x1234...abcd
```

The `--network` parameter is **required** and accepts:

- `mainnet` - Espresso mainnet on Ethereum mainnet
- `decaf` - Decaf testnet on Sepolia
- `local` - Local development (localhost RPC)

This creates a TOML config file with the appropriate contract addresses and RPC endpoints. With the config file you
don't need to provide the configuration values every time you run the CLI. If no config file exists, all values must be
provided via command-line arguments or environment variables.

NOTE: For this `init` command, wallet flags are specified _after_ the command. The `-c` flag (config path) goes before.

### Managing multiple network configurations

To work with multiple networks (e.g., both mainnet and decaf), use the `-c` flag to specify different config files:

```bash
# Create mainnet config with mnemonic from env var
MNEMONIC='your mnemonic' staking-cli -c mainnet.toml init --network mainnet --account-index 0

# Create decaf config with ledger
staking-cli -c decaf.toml init --network decaf --ledger --account-index 0

# Use specific config for commands
staking-cli -c mainnet.toml stake-table
staking-cli -c decaf.toml delegate --validator-address 0x... --amount 100
```

When no `-c` flag is provided, the CLI uses a platform-specific default path (e.g.,
`~/.config/espresso/espresso-staking-cli/config.toml` on Linux).

### Using a network without a config file

`--network mainnet|decaf|local` applies that network's built-in defaults, so read-only commands work with no setup:

```bash
staking-cli --network mainnet stake-table
staking-cli --network decaf stake-table-entry --address 0x...
```

`--network` conflicts with the config file, so that a config file left over from another network cannot silently change
what the flag means. If a config file exists, pass `--no-config` to use the built-in defaults instead:

```bash
staking-cli --no-config --network mainnet stake-table
```

Flags and environment variables still override the defaults, so an RPC that is down can be replaced without giving up
the rest:

```bash
staking-cli --network mainnet --rpc-url https://your-own-rpc.example stake-table
```

`--network` conflicts with `--stake-table-address`, because a different stake table is a different network. The conflict
also applies when the address comes from `STAKE_TABLE_ADDRESS`, so that variable has to be unset.

The two commands that read event logs, `stake-table` and `stake-table-entry`, fetch the whole range in one request and
split it into smaller ranges only if the provider refuses. If your provider caps the range, set
`ESPRESSO_L1_EVENTS_MAX_BLOCK_RANGE` to its limit to skip the request that would only be rejected. The value must be a
positive integer; anything else fails the command.

### Inspect the configuration

You can inspect the merged configuration by running:

```bash
staking-cli config
```

### View the stake table

You can use the following command to display the current L1 stake table:

```bash
staking-cli stake-table
```

Add `--compact` to abbreviate the long public keys, or `--format json` for machine readable output.

### Look up one address

`stake-table-entry` reports everything the stake table contract knows about a single address, on both sides: its own
validator registration, and the stake it has delegated to other validators.

```bash
# The signer's own entry
staking-cli stake-table-entry

# Any address
staking-cli stake-table-entry --address 0x...
```

By default the delegator and delegation lists are reduced to their totals, since a busy address can have hundreds. Pass
`--delegations` to list them, and `--format json` for machine readable output:

```bash
staking-cli stake-table-entry --address 0x... --delegations --format json
```

Pass `--l1-block-number` to query a past block instead of the latest one.

The amounts are derived from the contract's event log. Withdrawals claimed before the stake table was upgraded to V2
named only the delegator, not the validator they were claimed from, so they cannot be attributed and may leave the
amounts overstated. When any are found the command says so, and the JSON output sets `approximate` to `true`.

## Calldata Export (for Multisig Wallets)

If you're using a multisig wallet (e.g., Safe, Gnosis Safe) or other smart contract wallet, you can export the
transaction calldata instead of signing and sending the transaction directly. This allows you to propose the transaction
through your multisig's interface.

To export calldata for any command, add the `--export-calldata` flag:

```bash
# Export delegate calldata in Safe TX Builder format (default)
staking-cli --export-calldata delegate --validator-address 0x12...34 --amount 100

# Export as legacy JSON
staking-cli --export-calldata --format json delegate --validator-address 0x12...34 --amount 100

# Export as TOML
staking-cli --export-calldata --format toml delegate --validator-address 0x12...34 --amount 100

# Save to file
staking-cli --export-calldata --output delegate.json delegate --validator-address 0x12...34 --amount 100
```

The default output is [Safe Transaction Builder](https://help.safe.global/en/articles/40795-transaction-builder) JSON,
which can be imported directly into the Safe UI with decoded function calls:

```json
{
  "version": "1.0",
  "chainId": "1",
  "transactions": [
    {
      "to": "0x...",
      "value": "0",
      "data": null,
      "contractMethod": {
        "inputs": [
          { "internalType": "address", "name": "validator", "type": "address" },
          { "internalType": "uint256", "name": "amount", "type": "uint256" }
        ],
        "name": "delegate",
        "payable": false
      },
      "contractInputsValues": {
        "validator": "0x...",
        "amount": "100000000000000000000"
      }
    }
  ]
}
```

For operations with complex arguments (e.g., `register-validator`, `update-consensus-keys`), the Safe output falls back
to raw hex calldata since the struct arguments cannot be represented in the Safe TX Builder format.

Use `--format json` or `--format toml` for the legacy flat format:

```json
{
  "to": "0x...",
  "data": "0x...",
  "value": "0"
}
```

This works with all state-changing commands: `approve`, `delegate`, `undelegate`, `claim-withdrawal`,
`claim-validator-exit`, `claim-rewards`, `register-validator`, `update-commission`, `update-metadata-uri`,
`update-consensus-keys`, `update-network-config`, `update-x25519-key`, `update-p2p-addr`, `deregister-validator`, and
`transfer`.

Note: When using `--export-calldata`, no wallet/signer is required since the transaction is not sent.

### Calldata Simulation

By default, the CLI simulates exported calldata via `eth_call` to catch errors before you submit the transaction through
your multisig. Provide `--sender-address` (your multisig address) for accurate simulation:

```bash
staking-cli --export-calldata --sender-address 0xYourSafe... delegate --validator-address 0x12...34 --amount 100
```

To skip simulation (e.g., for batch exports):

```bash
staking-cli --export-calldata --skip-simulation delegate --validator-address 0x12...34 --amount 100
```

Note: The `claim-rewards` command always requires `--sender-address` (even with `--skip-simulation`) because the address
is needed to fetch the reward proof from the Espresso node:

```bash
staking-cli --export-calldata --sender-address 0xYourSafe... --espresso-url https://... claim-rewards
```

## Delegators (or stakers)

This section covers commands for stakers/delegators.

### Delegating

1.  Obtain ESP tokens for staking.
1.  Find the Ethereum address of a validator to delegate to.

    ```bash
    staking-cli stake-table
    ```

1.  Use the `approve` command to allow the stake table to spend your tokens.

    ```bash
    staking-cli approve --amount 123
    ```

1.  Use the `delegate` command to delegate your tokens to a validator.

    ```bash
    staking-cli delegate --validator-address 0x12...34 --amount 123
    ```

### Undelegating

1.  If you would like to undelegate your tokens, use the `undelegate` command.

    ```bash
    staking-cli undelegate --validator-address 0x12...34 --amount 123
    ```

1.  Wait for the exit escrow period to end (currently 1 week), then withdraw to your wallet.

    ```bash
    staking-cli claim-withdrawal --validator-address 0x12...34
    ```

### Recovering funds after a validator exit

1.  Wait for the exit escrow period to elapse after the validator deregistered itself (currently 1 week), then withdraw
    to your wallet by running

    ```bash
    staking-cli claim-validator-exit --validator-address 0x12...34
    ```

### Claiming staking rewards

Delegators and validators can earn staking rewards. To check and claim your rewards:

1.  Check your unclaimed rewards:

    ```bash
    staking-cli unclaimed-rewards
    ```

    This will display the amount of unclaimed rewards in ESP tokens.

2.  Claim your rewards:

    ```bash
    staking-cli claim-rewards
    ```

    This will transfer your unclaimed rewards to your wallet.

Note: You need to set the `espresso_url` in your config file or pass `--espresso-url` flag to use these commands.

## Node operators

This section covers commands for node operators.

### Supplying the Espresso keys

Validator operations need the node's Espresso keys: the BLS consensus key, the Schnorr state key, and the x25519
networking key. There are three ways to supply them:

1. **Individually**: `--consensus-private-key`, `--state-private-key` and `--x25519-key`, or a pre-signed payload (see
   [Exporting Node Signatures](#exporting-node-signatures)).
2. **From the node key mnemonic**: `--espresso-mnemonic`, optionally with `--espresso-key-index` (default `0`). All keys
   are derived with the same derivation `espresso-node` performs at startup, so a single mnemonic configures both the
   node and its on-chain registration.
3. **From the node's key file**: `--espresso-key-file <PATH>` (env `ESPRESSO_NODE_KEY_FILE`, the variable
   `espresso-node` reads), the `.env` file `keygen` writes. The keys are read as `espresso-node` reads them.

On a V4 stake table, `register-validator`, `update-consensus-keys` and `update-slh-dsa-key` also need the node's two
post-quantum keys: its SLH-DSA key and its Ed448 key. The mnemonic derives both and the key file holds them, as
`espresso-node` reads them; otherwise pass `--slh-dsa-private-key` (env `SLH_DSA_PRIVATE_KEY`) and `--ed448-private-key`
(env `ED448_PRIVATE_KEY`), each of which needs the other. A pre-signed payload does not supply them, so the mnemonic,
the key file or the keys must be on the host that sends the transaction.

**The Espresso mnemonic is not the Ethereum wallet mnemonic.** They are independent and both may be given:

|               | Ethereum wallet                    | Espresso node keys                               |
| ------------- | ---------------------------------- | ------------------------------------------------ |
| Derives       | the L1 account that signs and pays | the BLS, Schnorr, x25519, SLH-DSA and Ed448 keys |
| Flag          | `--mnemonic`                       | `--espresso-mnemonic`                            |
| Env var       | `MNEMONIC`                         | `ESPRESSO_NODE_KEY_MNEMONIC`                     |
| Index flag    | `--account-index`                  | `--espresso-key-index`                           |
| Index env var | `ACCOUNT_INDEX`                    | `ESPRESSO_NODE_KEY_INDEX`                        |
| Position      | before the command                 | after the command                                |
| Config file   | written by `init`                  | never read from or written to the config         |

The Espresso mnemonic is accepted only as a flag or an environment variable. `init` rejects it, so it never reaches the
config file.

The mnemonic and the key file are accepted by `register-validator`, `update-consensus-keys`, `update-slh-dsa-key`,
`update-x25519-key`, `update-network-config` and `export-node-signatures`. On V1 and V2 stake tables only the BLS and
Schnorr keys are used, because those contracts do not record an x25519 key. The SLH-DSA and Ed448 keys are used only on
V4 stake tables.

Passing the mnemonic and the key file together, or either of them together with a key it supplies
(`--consensus-private-key`, `--state-private-key`, `--node-signatures`, `--x25519-key`, `--slh-dsa-private-key` or
`--ed448-private-key`), is an error, not a precedence rule, so a stale key cannot silently replace one of the node's.
The check counts environment variables as well as flags, so the error can name a flag you did not type: on a host whose
environment sets `ESPRESSO_NODE_KEY_FILE`, a key flag fails. `--espresso-key-index` needs a mnemonic, the same
combination `espresso-node` requires.

`espresso-node` gives the individual `ESPRESSO_NODE_PRIVATE_*` variables precedence over its mnemonic and refuses them
next to its key file, so a host that sets one of them runs a key this CLI would not read; setting one alongside
`--espresso-mnemonic` or `--espresso-key-file` is therefore an error. Pass those keys with `--consensus-private-key`,
`--state-private-key`, `--x25519-key`, `--slh-dsa-private-key` and `--ed448-private-key` instead.

A key file without `ESPRESSO_NODE_PRIVATE_X25519_KEY` cannot register or update an x25519 key: the node then runs with a
random x25519 key that changes at every start, which no registration can match. Add the key to the file (`keygen` writes
one), restart the node with that file, then run the command. Likewise, on V4 the file must hold
`ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY` and `ESPRESSO_NODE_PRIVATE_ED448_KEY`.

The environment variable names are the ones `espresso-node` itself reads, so on a host that already has the node
mnemonic in its environment no extra flags are needed:

```bash
export ESPRESSO_NODE_KEY_MNEMONIC='...'
export ESPRESSO_NODE_KEY_INDEX=0
staking-cli register-validator --commission 4.99 \
    --metadata-uri https://my-validator.example.com/status/metrics \
    --p2p-addr validator.example.com:9000
```

On a V4 stake table the mnemonic also supplies the SLH-DSA and Ed448 keys, so the same command works there.

**Security:** the mnemonic is the validator's consensus identity, and it derives every keyset index, not just the one in
use. Prefer the environment variable over the command line, where it is visible in the process list and the shell
history. To keep Espresso and Ethereum keys on separate hosts, pre-sign instead (see
[Exporting Node Signatures](#exporting-node-signatures)). On a V4 stake table, export with the two post-quantum keys, so
that they too stay on the node host.

### Registering a validator

#### Validator Metadata

Metadata is optional and provides information displayed in the staking UI (name, description, icon, etc.).

Options for `--metadata-uri`:

1. **Node `/status/metrics` endpoint (recommended):**

- `--metadata-uri https://my-validator.example.com/status/metrics`
- Existing nodes already expose this.

2. **Custom JSON file:**

- `--metadata-uri https://example.com/metadata.json`
- See [JSON schema](#metadata-json-schema-for-custom-hosting).

3. **No metadata:** `--no-metadata-uri`

**Skipping validation:** If your metadata endpoint isn't ready yet, use `--skip-metadata-validation` after the
`--metadata-uri` argument:

```bash
staking-cli register-validator \
    --consensus-private-key BLS_SIGNING_KEY~... \
    --state-private-key SCHNORR_SIGNING_KEY~... \
    --commission 4.99 \
    --metadata-uri https://my-validator.example.com/status/metrics \
    --skip-metadata-validation
```

URL cannot exceed 2048 bytes.

The CLI automatically detects the format (JSON or OpenMetrics) by examining the content. This works with any hosting
service, including GitHub raw URLs.

Preview what will be extracted before registering:

```bash
staking-cli preview-metadata --metadata-uri https://my-validator.example.com/status/metrics
```

#### Registration Command

```bash
staking-cli register-validator \
    --consensus-private-key BLS_SIGNING_KEY~... \
    --state-private-key SCHNORR_SIGNING_KEY~... \
    --commission 4.99 \
    --metadata-uri https://my-validator.example.com/status/metrics \
    --x25519-key X25519_PUB_KEY~... \
    --p2p-addr validator.example.com:9000
```

Or, deriving all three keys from the node key mnemonic:

```bash
staking-cli register-validator \
    --espresso-mnemonic "$ESPRESSO_NODE_KEY_MNEMONIC" \
    --espresso-key-index 0 \
    --commission 4.99 \
    --metadata-uri https://my-validator.example.com/status/metrics \
    --p2p-addr validator.example.com:9000
```

Or, reading every key from the node's key file:

```bash
staking-cli register-validator \
    --espresso-key-file /path/to/node-keys.env \
    --commission 4.99 \
    --metadata-uri https://my-validator.example.com/status/metrics \
    --p2p-addr validator.example.com:9000
```

On a V4 stake table, registration also needs the node's SLH-DSA key and Ed448 key: from `--espresso-mnemonic` or
`--espresso-key-file`, or else `--slh-dsa-private-key` (env `SLH_DSA_PRIVATE_KEY`, the tagged base64 key the node reads
from `ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY`) and `--ed448-private-key` (env `ED448_PRIVATE_KEY`, the key the node reads
from `ESPRESSO_NODE_PRIVATE_ED448_KEY`). The CLI signs your Ethereum address with each, the proofs of possession nodes
check. V4 registers no BLS key: such a validator takes part in consensus only from the switch to the post-quantum keys.
The CLI still needs the BLS key (directly, from the mnemonic or key file, or in a pre-signed payload): it checks the
metadata URI against it, but does not send it. Older stake tables refuse `--slh-dsa-private-key` and
`--ed448-private-key`.

The `--x25519-key` and `--p2p-addr` arguments configure cliquenet peer discovery and are **required** on V3 and V4 stake
tables, unless `--espresso-mnemonic` or `--espresso-key-file` supplies the x25519 key, in which case `--x25519-key` must
be omitted. See [Configuring networking](#configuring-networking-x25519-key-and-p2p-address) for how to generate the
x25519 key and the accepted address format.

To avoid keys on the command line, use env vars (`CONSENSUS_PRIVATE_KEY`, `STATE_PRIVATE_KEY`, `X25519_KEY`, `P2P_ADDR`,
`SLH_DSA_PRIVATE_KEY`, `ED448_PRIVATE_KEY`, or `ESPRESSO_NODE_KEY_MNEMONIC`) or pre-signed signatures (see
[Exporting Node Signatures](#exporting-node-signatures)):

```bash
staking-cli register-validator --node-signatures signatures.json --commission 4.99 \
    --metadata-uri https://my-validator.example.com/status/metrics \
    --x25519-key X25519_PUB_KEY~... --p2p-addr validator.example.com:9000
```

Notes:

- Each Ethereum account needs gas funds (~300k gas for registration)
- Each BLS key (V1 to V3), each SLH-DSA key and each Ed448 key (V4) can only be registered once. On V4 the CLI checks
  both post-quantum keys before it sends or exports the call, also with `--skip-simulation`
- Each Ethereum account can only register one validator
- Commission can be updated later via `update-commission` (subject to rate limits)
- Metadata URL can be updated anytime via `update-metadata-uri`
- x25519 key and p2p address can be updated later via `update-x25519-key`, `update-p2p-addr`, or `update-network-config`

### Updating your commission

Validators can update their commission rate, subject to the following rate limits:

- Commission updates are limited to once per week (7 days by default)
- Commission increases are capped at 5% per update (e.g., from 10% to 15%)
- Commission decreases have no limit

To update your commission:

```bash
staking-cli update-commission --new-commission 7.5
```

The commission value is in percent with up to 2 decimal points: from 0.00 to 100.00.

Note: The minimum time interval and maximum increase are contract parameters that may be adjusted by governance.

### Updating your metadata URL

```bash
staking-cli update-metadata-uri --metadata-uri https://my-validator.example.com/status/metrics \
    --consensus-public-key BLS_VER_KEY~...
```

To skip validation (if endpoint isn't ready):

```bash
staking-cli update-metadata-uri --metadata-uri https://my-validator.example.com/status/metrics \
    --skip-metadata-validation
```

See [Validator Metadata](#validator-metadata) for format options. Use `--no-metadata-uri` to clear.

#### Metadata JSON Schema (for custom hosting)

If hosting a custom JSON file instead of using your node's metrics endpoint:

```json
{
  "pub_key": "BLS_VER_KEY~...",
  "name": "My Validator",
  "description": "Description",
  "company_name": "Acme Inc.",
  "company_website": "https://acme.com/",
  "client_version": "v1.0.0",
  "icon": {
    "14x14": { "@1x": "https://example.com/icon-14.png", "@2x": "...", "@3x": "..." },
    "24x24": { "@1x": "https://example.com/icon-24.png", "@2x": "...", "@3x": "..." }
  }
}
```

Only `pub_key` is required (must match your registered key to prevent impersonation). All other fields are optional.

### De-registering your validator

WARNING: running this command will remove your validator from the stake table and undelegate all the funds delegated to
it.

```bash
staking-cli deregister-validator
```

### Rotating your consensus keys

1.  Obtain your validator's new BLS and state private keys.
1.  Run

    ```bash
    staking-cli update-consensus-keys --consensus-private-key BLS_KEY --state-private-key STATE_KEY
    ```

    The new keys will become active in the 3rd epoch after the command is run.

    To avoid specifying the the keys on the command line they can be set via env vars

    ```text
    CONSENSUS_PRIVATE_KEY=BLS_SIGNING_KEY~...
    STATE_PRIVATE_KEY=SCHNORR_SIGNING_KEY~...
    ```

    Or derive both keys from the node key mnemonic:

    ```bash
    staking-cli update-consensus-keys --espresso-mnemonic MNEMONIC --espresso-key-index 0
    ```

    Alternatively, you can use pre-signed signatures:

    ```bash
    staking-cli update-consensus-keys --node-signatures signatures.json
    staking-cli update-consensus-keys --node-signatures signatures.toml --format toml
    ```

    On a V4 stake table, add `--slh-dsa-private-key` and `--ed448-private-key` (env `SLH_DSA_PRIVATE_KEY` and
    `ED448_PRIVATE_KEY`), unless `--espresso-mnemonic` or `--espresso-key-file` supplies them, or the
    `--node-signatures` payload carries their proofs: V4 rotates the state key, the SLH-DSA key and the Ed448 key
    together, and keeps the registered BLS key. The command refuses a BLS key other than the registered one, because the
    node must keep signing with it until the network switches to SLH-DSA. So on V4 pass the registered key with
    `--consensus-private-key` and the new one with `--state-private-key`. For a validator with a registered BLS key,
    `--espresso-mnemonic` cannot rotate keys on V4: one key index derives both keys, and the contract refuses a state
    key that is already registered. A validator registered on V4 has no BLS key: the command warns and sends no BLS key.

### Setting your SLH-DSA and Ed448 keys (StakeTable V4)

Once the stake table contract is on V4, every validator registers the SLH-DSA key and the Ed448 key its node signs with,
in one call. The keys must be on chain two to three epochs before the network switches to the post-quantum keys, or the
validator cannot vote after the switch.

```bash
staking-cli update-slh-dsa-key --slh-dsa-private-key SLH_DSA_SHA2_128F_SIGNING_KEY~... \
    --ed448-private-key ED448_SIGNING_KEY~...
```

The keys are the tagged base64 private keys the node reads from `ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY` and
`ESPRESSO_NODE_PRIVATE_ED448_KEY`; they can also come from the `SLH_DSA_PRIVATE_KEY` and `ED448_PRIVATE_KEY` environment
variables. A node that derives its keys from a mnemonic derives both keys too; then pass the same mnemonic and index
instead (or, for a node that reads a key file, `--espresso-key-file` with that file):

```bash
staking-cli update-slh-dsa-key --espresso-mnemonic MNEMONIC --espresso-key-index 0
```

Each SLH-DSA key and each Ed448 key can be registered once: to replace a key, register a new pair. The CLI signs your
Ethereum address with both keys; with `--export-calldata` it signs `--sender-address`.

### Configuring networking (x25519 key and p2p address)

Validators connect over cliquenet, a fully-connected, x25519-encrypted mesh that replaces the CDN and libp2p networking.
Each validator publishes two networking values in the stake table contract so peers can discover and connect to it:

- **x25519 public key**: identifies the validator for encrypted peer connections
- **p2p address**: the `host:port` other validators dial (IP or hostname, e.g. `10.0.0.1:9000` or
  `validator.example.com:9000`)

Generate the x25519 keypair with the node `keygen` utility:

```bash
keygen --scheme x25519
```

which prints:

```text
ESPRESSO_NODE_PUBLIC_X25519_KEY=X25519_PUB_KEY~...
ESPRESSO_NODE_PRIVATE_X25519_KEY=X25519_PRIV_KEY~...
```

The private key configures the node; the public key is registered on-chain with the commands below.

New validators provide both values at registration (see [Registration Command](#registration-command)). Validators
registered before the V3 stake table set both values once with `update-network-config`:

```bash
staking-cli update-network-config \
    --x25519-key X25519_PUB_KEY~... \
    --p2p-addr validator.example.com:9000
```

To change only one value later:

```bash
# Rotate the x25519 key
staking-cli update-x25519-key --x25519-key X25519_PUB_KEY~...

# Change the p2p address
staking-cli update-p2p-addr --p2p-addr validator.example.com:9000
```

`update-x25519-key` and `update-network-config` also take the key from the node key mnemonic or key file instead:

```bash
staking-cli update-x25519-key --espresso-mnemonic MNEMONIC --espresso-key-index 0
```

All three commands accept the env vars `X25519_KEY` and `P2P_ADDR`, and support `--export-calldata` for multisig
wallets.

They reject a p2p address that other validators cannot reach: one that is not publicly routable, or a name that does not
resolve to a publicly routable address. Pass `--skip-reachability-check` to register such an address anyway, for example
when the name only resolves once the node is deployed.

### Exporting Node Signatures

To avoid mixing Espresso and Ethereum keys on a single host we can pre-sign the validator address for registration and
key updates. The exported payload can later be used to build the Ethereum transaction on another host.

The payload holds the BLS and Schnorr proofs. Given the node's two post-quantum keys (`--slh-dsa-private-key` and
`--ed448-private-key`, `--espresso-mnemonic`, which derives both, or `--espresso-key-file`, which holds both), it also
holds the SLH-DSA and Ed448 proofs that a V4 stake table takes. `register-validator` and `update-consensus-keys` on V4
then send those proofs and need no post-quantum key on the host that sends the transaction. Passing the key flags as
well as such a payload is an error. A payload without the proofs still works on V4 together with the key flags. Older
stake tables do not send the proofs, and warn.

```bash
staking-cli export-node-signatures --address 0x12...34 \
    --consensus-private-key <BLS_KEY> --state-private-key <STATE_KEY> \
    --slh-dsa-private-key <SLH_DSA_KEY> --ed448-private-key <ED448_KEY>
```

The keys can also come from the node key mnemonic, which is the usual case on the node host:

```bash
staking-cli export-node-signatures --address 0x12...34 \
    --espresso-mnemonic MNEMONIC --espresso-key-index 0
```

Output formats:

- JSON to stdout (default):
  `staking-cli export-node-signatures --address 0x12...34 --consensus-private-key <BLS_KEY> --state-private-key <STATE_KEY>`
- JSON to file: `--output signatures.json`
- TOML to file: `--output signatures.toml`
- Explicit format override: `--output signatures.json --format toml` (saves TOML content to .json file)

The command will generate a signature payload file that doesn't contain any secrets:

```toml
address = "0x..."
bls_vk = "BLS_VER_KEY~..."
bls_signature = "BLS_SIG~..."
schnorr_vk = "SCHNORR_VER_KEY~..."
schnorr_signature = "SCHNORR_SIG~..."

# Only with the post-quantum keys:
[pq.slh_dsa]
slh_dsa_vk = "SLH_DSA_SHA2_128F_VER_KEY~..."
slh_dsa_signature = "SLH_DSA_SHA2_128F_SIG~..."

[pq.ed448]
ed448_vk = "ED448_VER_KEY~..."
ed448_signature = "ED448_SIG~..."
```

The exported signatures can then be used in validator operations:

```bash
staking-cli register-validator --node-signatures signatures.json --commission 4.99
staking-cli update-consensus-keys --node-signatures signatures.json
```

Format handling:

- File extension auto-detection: `.json` and `.toml` files are automatically parsed in the correct format
- Stdin defaults to JSON: `cat signatures.json | staking-cli register-validator --node-signatures - --commission 4.99`
- Explicit format for stdin:
  `cat signatures.toml | staking-cli register-validator --node-signatures - --format toml --commission 4.99`

### Demo Commands

The `demo` subcommand provides tools for testing and demonstration purposes. See [DEVELOPER_DOCS.md](DEVELOPER_DOCS.md)
for details.
