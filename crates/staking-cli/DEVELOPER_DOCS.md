# staking-cli Developer Docs

The staking-cli can be used to fund the stake table on L1 for our testnet and demos.

<!-- markdown-toc start - Don't edit this section. Run M-x markdown-toc-refresh-toc -->

**Table of Contents**

- [staking-cli Developer Docs](#staking-cli-developer-docs)
  - [Demo Commands](#demo-commands)
    - [`demo stake`](#demo-stake)
    - [`demo update-slh-dsa-keys`](#demo-update-slh-dsa-keys)
    - [`demo delegate`](#demo-delegate)
    - [`demo undelegate`](#demo-undelegate)
    - [`demo churn`](#demo-churn)
  - [Delegation Configurations](#delegation-configurations)
  - [Deprecated Commands](#deprecated-commands)

<!-- markdown-toc end -->

## Demo Commands

The `demo` subcommand provides tools for testing and demonstration purposes.

### `demo stake`

Register validators and create delegators for testing.

    staking-cli demo stake --num-validators 5

Options:

- `--num-validators`: Number of validators to register (default: 5)
- `--num-delegators-per-validator`: Number of delegators per validator (default: random 2-5, max: 100,000)
- `--delegation-config`: Delegation configuration mode (default: variable-amounts)
  - `equal-amounts`: All validators have equal delegation amounts
  - `variable-amounts`: Variable delegation amounts per validator
  - `multiple-delegators`: Multiple delegators per validator
  - `no-self-delegation`: Validators do not self-delegate

Example:

    staking-cli demo stake --num-validators 10 --num-delegators-per-validator 50

Validator consensus keys (BLS, Schnorr state, x25519) are loaded as follows:

- If `ESPRESSO_NODE_KEY_MNEMONIC` is set, all three keys are derived from that mnemonic at index
  `DEMO_VALIDATOR_START_INDEX + N` (currently `20 + N`), matching the Ethereum signer account index for the same
  validator. This matches the derivation `espresso-node` performs at startup, so a single mnemonic configures both the
  nodes and this registration step.
- Otherwise, keys are read per validator from `ESPRESSO_DEMO_NODE_STAKING_PRIVATE_KEY_{N}`,
  `ESPRESSO_DEMO_NODE_STATE_PRIVATE_KEY_{N}`, and `ESPRESSO_DEMO_NODE_X25519_PRIVATE_KEY_{N}`.

The mnemonic takes precedence: when it is set, the per-validator key env vars are ignored.

The stake table version decides whether validators get an SLH-DSA key:

- On V1 to V3, validators register their BLS key and no SLH-DSA key.
- On V4, validators register through `registerValidatorV4`, with an SLH-DSA key and no BLS key. The SLH-DSA key is
  derived from `ESPRESSO_NODE_KEY_MNEMONIC` at the same index, so `demo stake` on V4 needs the mnemonic; without it the
  command fails before it sends anything. Such validators take part in consensus only after the switch to SLH-DSA.

To give SLH-DSA keys to validators that also have a BLS key, register them on V3, upgrade the stake table to V4
(`deploy --upgrade-stake-table-v4`), then run [`demo update-slh-dsa-keys`](#demo-update-slh-dsa-keys).

The p2p advertise address can be configured in two ways:

- Set `ESPRESSO_DEMO_NODE_CLIQUENET_ADVERTISE_HOSTNAME` and `ESPRESSO_DEMO_NODE_CLIQUENET_ADVERTISE_BASE_PORT`. The
  registered address for validator `N` is then `{hostname}:{base_port + N}`. This scales to any number of validators.
- Otherwise set `ESPRESSO_DEMO_NODE_CLIQUENET_ADVERTISE_ADDRESS_{N}` per validator.

### `demo update-slh-dsa-keys`

Set the SLH-DSA key of validators that `demo stake` registered before the stake table upgrade to V4.

    staking-cli demo update-slh-dsa-keys --num-validators 5

Options:

- `--num-validators`: Number of validators to update (default: 5)

For each validator `N` the command sends `updateSlhDsaKey` from the account `demo stake` registered, with the key that
`ESPRESSO_NODE_KEY_MNEMONIC` derives at index `20 + N`, the key the node signs with. It needs the mnemonic and a V4
stake table. A validator that already has its key is skipped, so the command can be run again after a failure. If
another account holds the derived key, or the validator replaced it, the command fails and names the validator: the
contract never takes a used key again.

### `demo delegate`

Mass delegate to existing validators with deterministic delegator generation.

    staking-cli demo delegate \
      --validators 0xAAA,0xBBB,0xCCC \
      --delegator-start-index 0 \
      --num-delegators 100 \
      --min-amount 100 \
      --max-amount 500

Options:

- `--validators`: Comma-separated validator addresses to delegate to
- `--delegator-start-index`: Starting index for deterministic delegator generation
- `--num-delegators`: Number of delegators to create
- `--min-amount`: Minimum delegation amount in ESP
- `--max-amount`: Maximum delegation amount in ESP
- `--log-path`: Path to transaction log file for recoverable execution (default:
  `~/.local/share/espresso-staking-cli/tx_log.json`)
- `--concurrency`: Number of concurrent transaction submissions (default: 20)

Delegators are distributed round-robin across validators. The transaction log enables resumable execution if
interrupted.

### `demo undelegate`

Mass undelegate from validators. Queries on-chain delegation amounts and undelegates everything.

    staking-cli demo undelegate \
      --validators 0xAAA,0xBBB \
      --delegator-start-index 0 \
      --num-delegators 100

Options:

- `--validators`: Comma-separated validator addresses to undelegate from
- `--delegator-start-index`: Starting index for delegator generation
- `--num-delegators`: Number of delegators
- `--log-path`: Path to transaction log file for recoverable execution (default:
  `~/.local/share/espresso-staking-cli/tx_log.json`)
- `--concurrency`: Number of concurrent transaction submissions (default: 20)

Skips delegators with zero delegation to a validator. The transaction log enables resumable execution if interrupted.

### `demo churn`

Continuous delegation/undelegation activity forever. Useful for testing stake table changes.

    staking-cli demo churn \
      --validator-start-index 20 \
      --num-validators 5 \
      --delegator-start-index 0 \
      --num-delegators 50 \
      --min-amount 100 \
      --max-amount 500 \
      --delay 2s

Options:

- `--validator-start-index`: Starting mnemonic index for validators (default: 20)
- `--num-validators`: Number of validators to target
- `--delegator-start-index`: Starting index for delegator generation
- `--num-delegators`: Number of delegators in the pool
- `--min-amount`: Minimum delegation amount in ESP
- `--max-amount`: Maximum delegation amount in ESP
- `--delay`: Delay between operations (default: "1s")

The churn loop picks random delegators and either delegates (if idle) or undelegates (if delegated).

## Delegation Configurations

Currently supported delegation configurations for `demo stake`:

1. Equal amounts: each validator self delegates an equal amount. Leading to uniform staking weights.
2. Variable amounts: validators delegate 100, 200, ..., 500 ESP tokens in order. This is currently the default because
   it used to be the only option.
3. Multiple delegators: Like 2, but also adds a randomly chosen number of other delegators to each validator.
4. No self-delegation: Validators do not self-delegate, only external delegators.

## Deprecated Commands

The `stake-for-demo` command is deprecated and will be removed in a future release. Use `demo stake` instead.
