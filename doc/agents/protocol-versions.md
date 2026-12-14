# Protocol versions

`crates/versions/src/lib.rs` is the source of truth for version constants and for `Upgrade { base, target }`.
`crates/espresso/types/src/v0/mod.rs` re-declares 0.2-0.5 as `StaticVersion` aliases (`FeeVersion`, `EpochVersion`,
`DrbAndHeaderUpgradeVersion`, `EpochRewardVersion`). Per-version types live in `crates/espresso/types/src/v0/v0_*/`.

- V0_1: base Header, ChainConfig, Transaction, ADVZ VID proofs
- V0_2, `FEE_VERSION`: fee support
- V0_3, `EPOCH_VERSION`: PoS, stake_table_contract, reward_merkle_tree, AvidM VID proofs
- V0_4, `DRB_AND_HEADER_UPGRADE_VERSION`: header adds timestamp_millis, total_reward_distributed, RewardMerkleTreeV2
- V0_5, `EPOCH_REWARD_VERSION` (also `DRB_FIX_VERSION`): per-epoch rewards; header adds next_stake_table_hash,
  leader_counts
- V0_6, `NEW_PROTOCOL_VERSION`: AvidmGf2 VID proofs, cliquenet, DA upgrade; reuses the V0_5 header; no fees, no L1
  deposit reads, fee tree untouched
- V0_7, `TIMEOUT_EPOCH_VERSION` (also `LARGE_BLOCK_VERSION`, `NO_BUILDER_COMMITMENT_VERSION`, `MAX_SUPPORTED_VERSION`):
  - timeout votes and certificates bind the epoch (`TimeoutData3`, `TimeoutVote3`, `TimeoutCertificate3`,
    `CatchupEvidence::Tc3`; form chosen by `UpgradeLock::timeout_epoch_bound`)
  - `Header::V7` is the V0_6 header without `builder_commitment`
  - `CANONICAL_STAKE_TABLE_ORDER_VERSION`: for epochs whose root header is at this version or later,
    `select_active_validator_set()` ranks equal stakes by address and lists the committee by address, so the committee
    depends only on what the stake table hash covers, not on registration order
  - `LargeBlock` chain-config change raises `max_block_size`, run by the new protocol's upgrade sub-protocol
    (`crates/hotshot/new-protocol/src/upgrade.rs`)
  - vote rules switch to the certificate rule (`UpgradeLock::certificate_rule`):
    - `TimeoutData3` signs the signer's lock; `TimeoutCertificate3` groups its signers by lock and carries the latest
      lock's `Certificate1`
    - no vote2 at or before a view the node sent a timeout vote for
    - after a timeout, a vote1 checks the parent against the certificate's lock
    - locks are ordered by epoch, then view
  - an epoch's last block without a `Certificate2` is committed by a re-vote (`ReVote`) at a later view; the next
    epoch's first block names the block's own `Certificate1`, persisted as `boundary_qc2` (migration `V1506`)
- V0_8, `SLH_DSA_VERSION` (not supported yet, above `MAX_SUPPORTED_VERSION`): the signing version
  - a stake table selected at a root header of this version or later names its members by SLH-DSA key, not BLS key
    (`consensus_scheme`); eligibility requires an SLH-DSA key (`AuthenticatedValidator::ensure_eligible`),
    registered on `StakeTableV4`
  - an epoch signs with the scheme of its stake table's keys (`EpochMembership::signature_scheme`), so the two epochs
    after the upgrade still sign with BLS
  - stored stake tables record their key form (`stake_scheme`, migration `V1603`)

What a network runs: `base_version` and `upgrade_version` in `data/genesis/<network>.toml`. Live confirmation is
`consensus_genesis{base_version,upgrade_version}` from `/v1/status/metrics`, see `doc/agents/live-chains.md`.
