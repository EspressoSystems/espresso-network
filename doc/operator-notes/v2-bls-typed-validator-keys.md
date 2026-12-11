### v2 validator entries drop their BLS-typed key at the switch to SLH-DSA

Urgency: Medium

For anyone running explorers, dashboards or scripts on the v2 stake table or participation APIs (`/v2/node/stake-table`,
`/v2/node/participation/proposal`, `/v2/node/participation/vote`, or their gRPC methods).

- `StakeTableEntry.stake_key` and `ParticipationEntry.key` (`stakeKey` and `key` in JSON) are deprecated. Read
  `consensus_key` (`consensusKey`) instead, which holds the validator's key of either signature scheme.
- From the first epoch that signs with SLH-DSA on, the deprecated fields are absent from every entry. That is epoch R+2,
  where R is the epoch of the first 0.8 epoch root; the epoch is announced once the upgrade is decided. Move to
  `consensus_key` before then.
- A validator's consensus key changes at that epoch, from its BLS key to its SLH-DSA key, and its L1 `account` does not.
  Follow a validator across the switch by `account`, which each entry of an L1-selected stake table carries.
