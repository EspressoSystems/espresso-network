### 0.8 headers carry `parent_leaf_commitment`

The 0.8 header is the 0.7 header plus `parent_leaf_commitment`, the commitment of the leaf at the previous height. The
header commitment covers it. The value is TaggedBase64 `COMMIT~` and all-zero in a genesis header. `data/v8/header.json`
is a reference header and `data/v8/header.bin` its binary form.

Before a network you follow upgrades to 0.8, update everything that decodes a header or recomputes its commitment:

- Rust crates from this repository, including the light client: build from this release or later. Older builds fail to
  decode a 0.8 header.
- The crypto helper library: use the build published with this release or a later one, for the same reason.
- The Go SDK: use a version whose 0.8 header has `ParentLeafCommitment`. An older SDK ignores the field and returns a
  wrong header commitment **without an error**. From this version on, the SDK returns an error for a header version or
  header field that it does not know, so upgrade it before every protocol upgrade.
- Your own port of the header commitment: append the field `parent_leaf_commitment` after `next_stake_table_hash`.

On the v2 API, the `v8` arm of a header response gains `parentLeafCommitment`. Earlier versions do not have it.
