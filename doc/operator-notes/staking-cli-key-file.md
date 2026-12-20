### staking-cli reads the node's key file, and refuses key flags next to it

Urgency: Low

`staking-cli` can read the validator's keys from the node's own key file: `--espresso-key-file <path>` or
`ESPRESSO_NODE_KEY_FILE`, the variable `espresso-node` reads. On a host whose environment sets `ESPRESSO_NODE_KEY_FILE`,
a command that also passes `--consensus-private-key`, `--state-private-key`, `--x25519-key`, `--node-signatures`,
`--slh-dsa-private-key` or `--ed448-private-key` now fails: drop those flags and let the CLI read the file, or unset
`ESPRESSO_NODE_KEY_FILE` for that command.

A key file without `ESPRESSO_NODE_PRIVATE_X25519_KEY` cannot register or update an x25519 key, because the node then
runs with a random key. Add the key to the file (`keygen` writes one) and restart the node before you register it.
