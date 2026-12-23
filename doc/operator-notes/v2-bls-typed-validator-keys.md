### v2 validator entries drop their BLS-typed key at the switch to SLH-DSA

Urgency: Medium

For anyone running explorers, dashboards or scripts on the v2 stake table, participation or HotShot config APIs
(`/v2/node/stake-table`, `/v2/node/participation/proposal`, `/v2/node/participation/vote`, `/v2/config/hotshot`, or
their gRPC methods).

- `StakeTableEntry.stake_key` and `ParticipationEntry.key` (`stakeKey` and `key` in JSON) are deprecated. Read
  `consensus_key` (`consensusKey`) instead, which holds the validator's key of either signature scheme.
- From the first epoch that signs with SLH-DSA on, the deprecated fields are unset in every entry of a stake table or a
  participation response. That is epoch R+2, where R is the epoch of the first 0.8 epoch root; the epoch is announced
  once the upgrade is decided. Move to `consensus_key` before then.
- Unset means the JSON omits the field, and a gRPC client that reads through the unset message gets its default, an
  empty key string, not an error. Nothing fails on the wire, so a client that still reads the old field finds no key
  rather than an error.
- `/v2/config/hotshot` serves the same entries in `known_nodes_with_stake`, `known_da_nodes` and each `committee` of
  `da_committees`. They name the key each peer was configured with, whatever the current epoch signs with: a peer
  configured by BLS key keeps `stake_key` after the switch, and one configured by SLH-DSA key has only `consensus_key`.
- A validator's consensus key changes at that epoch, from its BLS key to its SLH-DSA key, and its L1 `account` does not.
  Follow a validator across the switch by `account`, which each entry of an L1-selected stake table carries.
