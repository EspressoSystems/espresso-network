### Register your SLH-DSA and Ed448 keys once the stake table is on V4

Urgency: Medium

After the stake table contract is upgraded to StakeTableV4, every validator registers the SLH-DSA key and the Ed448 key
its node signs with, in one call: `staking-cli update-slh-dsa-key --slh-dsa-private-key <key> --ed448-private-key <key>`
(or `SLH_DSA_PRIVATE_KEY` and `ED448_PRIVATE_KEY`), with the tagged base64 keys the node reads from
`ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY` and `ESPRESSO_NODE_PRIVATE_ED448_KEY`. A node that derives its keys from a mnemonic
derives both keys too: then run
`staking-cli update-slh-dsa-key --espresso-mnemonic <mnemonic> --espresso-key-index <index>` with the node's mnemonic
and index. Keys registered later than two to three epochs before the network switches to the post-quantum keys leave the
validator unable to vote after the switch.

On V4, `register-validator` and `update-consensus-keys` also need both keys, from `--slh-dsa-private-key` and
`--ed448-private-key` or from `--espresso-mnemonic`. `update-consensus-keys` keeps the registered BLS key and refuses
another one.
