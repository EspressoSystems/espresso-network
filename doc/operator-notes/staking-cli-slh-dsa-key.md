### Register your SLH-DSA key once the stake table is on V4

Urgency: Medium

After the stake table contract is upgraded to StakeTableV4, every validator registers the SLH-DSA key its node signs
with: `staking-cli update-slh-dsa-key --slh-dsa-private-key <key>` (or `SLH_DSA_PRIVATE_KEY`), with the tagged base64
key the node reads from `ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY`. A node that derives its keys from a mnemonic derives its
SLH-DSA key too: then run `staking-cli update-slh-dsa-key --espresso-mnemonic <mnemonic> --espresso-key-index <index>`
with the node's mnemonic and index. A key registered later than two to three epochs before the network switches to
SLH-DSA leaves the validator unable to vote after the switch.

On V4, `register-validator` and `update-consensus-keys` also need the SLH-DSA key, from `--slh-dsa-private-key` or
`--espresso-mnemonic`. `update-consensus-keys` keeps the registered BLS key and refuses another one.
