//! The v1 fee-state routes: paths in the fee tree that a header commits to.
//!
//! The fee balances do not change under the new protocol, so the store keeps one set of them. A
//! snapshot is served if its root is that set's: the tree is then built from the set, and its
//! paths are those of every height whose header names that root. So the `commit` form needs no
//! lookup of a height either.

use anyhow::{Context, ensure};
use espresso_api::{
    error::AvailabilityError,
    v1::{FeeStateApi, Snapshot, merklized_state::FeeStatePath},
};
use espresso_types::{
    FEE_MERKLE_TREE_HEIGHT, FeeAccount, FeeAmount, FeeMerkleCommitment, FeeMerkleTree,
};
use hotshot_types::data::BlockNumber;
use jf_merkle_tree_compat::{
    LookupResult, MerkleCommitment, MerkleTreeScheme, UniversalMerkleTreeScheme,
    prelude::Sha3Digest,
};
use tagged_base64::TaggedBase64;

use super::{V1, error};
use crate::reader::Wait;

#[tonic::async_trait]
impl FeeStateApi for V1 {
    /// The path to `key` in the fee tree of the snapshot, as the tree's own lookup gives it, as
    /// `espresso-node` stores it. An account the tree lacks gets the path that proves it absent.
    ///
    /// A height is a snapshot only if the store keeps its state, as `espresso-node` serves only
    /// the heights its merklized state reached.
    async fn get_fee_state_path(
        &self,
        snapshot: Snapshot,
        key: String,
    ) -> anyhow::Result<FeeStatePath> {
        let bad_request = |message: &str| AvailabilityError::BadRequest(message.into());
        let key: FeeAccount = key
            .parse()
            .map_err(|_| bad_request("failed to parse Key param"))?;
        let root: FeeMerkleCommitment = match snapshot {
            Snapshot::Height(height) => {
                let row = self.0.reader.store().state_row(BlockNumber::new(height));
                row.await?.ok_or_else(|| {
                    AvailabilityError::NotFound(format!("no state kept after height {height}"))
                })?;
                let item = self.0.reader.item(height, Wait::Briefly).await;
                item.map_err(error)?
                    .proposal
                    .block_header()
                    .fee_merkle_tree_root()
            },
            Snapshot::Commit(commit) => {
                let parsed: TaggedBase64 = commit
                    .parse()
                    .map_err(|_| bad_request("failed to parse commit param"))?;
                (&parsed)
                    .try_into()
                    .map_err(|_| bad_request("failed to parse commit param"))?
            },
        };
        let balances = self.0.reader.store().fee_balances().await?;
        let balances = balances.ok_or_else(no_fee_balances)?;
        let tree = FeeMerkleTree::from_kv_set(FEE_MERKLE_TREE_HEIGHT, balances)
            .context("building the fee tree")?;
        if tree.commitment() != root {
            let message = format!("the store keeps no fee balances of root {root}");
            return Err(AvailabilityError::NotFound(message).into());
        }
        let (path, proven) = match tree.universal_lookup(key) {
            LookupResult::Ok(_, path) => {
                let proven = path.verify_membership_proof::<Sha3Digest>(&root.digest())?;
                (path, proven.is_ok())
            },
            LookupResult::NotFound(path) => {
                let proven = path.verify_non_membership_proof::<Sha3Digest>(&root.digest())?;
                (path, proven)
            },
            LookupResult::NotInMemory => anyhow::bail!("the fee tree forgot account {key}"),
        };
        ensure!(proven, "the path to {key} does not lead to the fee root");
        Ok(path)
    }

    /// The newest height whose state the store keeps.
    async fn get_fee_state_height(&self) -> anyhow::Result<u64> {
        let newest = self.0.reader.store().newest_state_row().await?;
        Ok(newest.map_or(0, |(height, _)| height.u64()))
    }

    /// The balance of `address` in the fee balances the store keeps, the newest ones.
    async fn get_fee_balance_latest(&self, address: String) -> anyhow::Result<Option<FeeAmount>> {
        let account: FeeAccount = address
            .parse()
            .map_err(|_| AvailabilityError::BadRequest("failed to parse address".into()))?;
        let balances = self.0.reader.store().fee_balances().await?;
        let balances = balances.ok_or_else(no_fee_balances)?;
        let balance = balances.into_iter().find(|(owner, _)| *owner == account);
        Ok(balance.map(|(_, amount)| amount))
    }
}

/// The error of a store that keeps no fee balances yet.
fn no_fee_balances() -> anyhow::Error {
    AvailabilityError::NotFound("the store keeps no fee balances".into()).into()
}
