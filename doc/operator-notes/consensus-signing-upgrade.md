### Load the SLH-DSA consensus key before installing this release

Urgency: High

Every node that loads a validator key set needs its SLH-DSA secret at startup, including while the network is on 0.7. A
mnemonic derives the secret at the configured index. With a key file or explicit keys, supply
`ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY` alongside the existing keys. Keep the BLS secret configured. Verify that the
corresponding public key is registered on L1 and appears in the voting epoch's validator record before the upgrade
window.
