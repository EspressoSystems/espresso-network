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
- V0_7, `TIMEOUT_EPOCH_VERSION` (also `LARGE_BLOCK_VERSION`, `NO_BUILDER_COMMITMENT_VERSION`):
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
    epoch's first block names the block's own `Certificate1`, persisted as `boundary_qc2` (migration `V1602`)
- V0_8, `SLH_DSA_VERSION` (also `MAX_SUPPORTED_VERSION`): a versioned header with the V0_7 fields. An epoch whose active
  set is selected at a root header of this version or later signs consensus messages with SLH-DSA. Certificates of such
  an epoch are not relayed, except at an epoch change: a holder broadcasts a hint and peers fetch the certificate
  (`crates/hotshot/new-protocol/src/message/certificate.rs`).

What a network runs: `version` of its latest header, see `doc/agents/live-chains.md`. What this checkout configures for
it: `base_version` and `upgrade_version` in `data/genesis/<network>.toml`.
