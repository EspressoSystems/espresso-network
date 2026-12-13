# Solidity

## Critical rules

**MUST:**

- Run `forge fmt` before committing
- Emit events for all state changes external systems track
- After ABI changes: `just gen-bindings`

**NEVER:**

- Modify V1 contract storage layout (V2 inherits V1; breaks upgrades). Storage is append-only across versions.

## Commands

```bash
just contracts-test-forge             # unit tests (plain forge test needs .#contracts)
just sol-test                         # full suite (unit, fuzz, invariant)
just gen-bindings                     # regenerate Rust bindings after ABI changes
```

## Project conventions

- Use `vm.expectEmit()` without arguments where possible in tests.

## Key contracts (`contracts/src/`)

- `LightClient.sol` / `LightClientV2.sol` / `LightClientV3.sol`: verifies HotShot state proofs, stores block
  commitments; `authRoot` is V3 only. `LightClientArbitrum*.sol` are the Arbitrum-deployment variants.
- `StakeTable.sol` / `StakeTableV2.sol` / `StakeTableV3.sol` / `StakeTableV4.sol`: validator staking, delegations,
  withdrawals, x25519/p2p registration (V3, fast finality), SLH-DSA key registration (V4)
- `FeeContract.sol`: builder fee deposits
- `EspToken.sol` / `EspTokenV2.sol`: ESP token (ERC20)
- `RewardClaim.sol`: validator reward distribution; verifies merkle proofs against `lightClient.authRoot()`

## Version compatibility

ABIs are supersets across versions: each version includes the previous one.

- Runtime code (contract calls, event decoding from Rust): use the bindings of the newest version whose events
  `StakeTableEvent` (`crates/espresso/types/src/v0/v0_3/stake_table.rs`) decodes.
- V1/V2 bindings: only for deploy/upgrade code.

## Upgrades

See `doc/smart-contract-upgrades.md`.
