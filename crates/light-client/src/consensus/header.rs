//! Types for fetching and verifying headers from an untrusted provider.

use anyhow::{Context, Result, anyhow, ensure};
use committable::Committable;
use espresso_types::{BLOCK_MERKLE_TREE_HEIGHT, BlockMerkleTree, Header};
use jf_merkle_tree_compat::{
    ForgetableMerkleTreeScheme, MerkleCommitment, MerkleTreeScheme, prelude::MerkleNode,
};
use serde::{Deserialize, Serialize};

/// A proof that a header is finalized, relative to some known-finalized leaf.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct HeaderProof {
    header: Header,
    proof: <BlockMerkleTree as MerkleTreeScheme>::MembershipProof,
}

impl HeaderProof {
    /// Construct a [`HeaderProof`] from the header itself and a Merkle inclusion proof.
    pub fn new(
        header: Header,
        proof: <BlockMerkleTree as MerkleTreeScheme>::MembershipProof,
    ) -> Self {
        Self { header, proof }
    }

    /// Inspect the header without verifying it.
    pub fn header(&self) -> &Header {
        &self.header
    }

    /// Inspect the Merkle inclusion proof without verifying it.
    pub fn proof(&self) -> &<BlockMerkleTree as MerkleTreeScheme>::MembershipProof {
        &self.proof
    }

    /// Verify a [`HeaderProof`] and get the verified header if valid.
    pub fn verify(self, root: <BlockMerkleTree as MerkleTreeScheme>::Commitment) -> Result<Header> {
        self.verify_proof(root)?;
        Ok(self.header)
    }

    /// Like [`verify`](Self::verify), and also checks that the header is at `expected_height`.
    pub fn verify_at_height(
        self,
        root: <BlockMerkleTree as MerkleTreeScheme>::Commitment,
        expected_height: u64,
    ) -> Result<Header> {
        let header = self.verify(root)?;
        ensure!(
            header.height() == expected_height,
            "header proof is for height {}, expected {expected_height}",
            header.height()
        );
        Ok(header)
    }

    /// Verify a [`HeaderProof`] and get a reference to the verified header if valid.
    ///
    /// This is the same as [`verify`](Self::verify), but returns the result as a reference rather
    /// than consuming `self`.
    pub fn verify_ref(
        &self,
        root: <BlockMerkleTree as MerkleTreeScheme>::Commitment,
    ) -> Result<&Header> {
        self.verify_proof(root)?;
        Ok(&self.header)
    }

    /// The block Merkle tree with this header as its last one, if `root` is the root of that tree.
    ///
    /// Later headers can be pushed to it. That needs only the path to the last header, which is why
    /// one proof is enough to check a whole run of headers against the root above them.
    pub fn into_tree(
        self,
        root: <BlockMerkleTree as MerkleTreeScheme>::Commitment,
    ) -> Result<BlockMerkleTree> {
        ensure!(
            root.height() == BLOCK_MERKLE_TREE_HEIGHT
                && root.size().checked_sub(1) == Some(self.header.height()),
            "header {} is not the last one under {root}",
            self.header.height()
        );
        // The tree takes these nodes as they are, and pushing to it panics if one has too few
        // children.
        let well_formed = self.proof.proof.iter().skip(1).all(|node| match node {
            MerkleNode::Branch { children, .. } => {
                children.len() == BlockMerkleTree::ARITY
                    && children.iter().all(|child| {
                        matches!(
                            **child,
                            MerkleNode::Empty | MerkleNode::ForgettenSubtree { .. }
                        )
                    })
            },
            _ => false,
        });
        ensure!(well_formed, "malformed proof");

        let mut tree = BlockMerkleTree::from_commitment(root);
        tree.remember(self.header.height(), self.header.commit(), &self.proof)
            .context("incorrect proof for the last header")?;
        Ok(tree)
    }

    fn verify_proof(&self, root: <BlockMerkleTree as MerkleTreeScheme>::Commitment) -> Result<()> {
        // Check that the proof is actually for the correct header, before verifying the proof
        // (which is slightly more expensive).
        ensure!(
            self.proof.elem() == Some(&self.header.commit()),
            "proof is not for the correct header"
        );
        ensure!(
            self.proof.index() == &self.header.height(),
            "proof is not for the correct height"
        );

        BlockMerkleTree::verify(root, self.header.height(), &self.proof)
            .context("malformed proof")?
            .map_err(|()| {
                anyhow!(
                    "incorrect proof for element {} relative to {root}",
                    self.header.height()
                )
            })?;
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use std::sync::Arc;

    use jf_merkle_tree_compat::{AppendableMerkleTreeScheme, prelude::SHA3MerkleTree};
    use pretty_assertions::assert_eq;
    use versions::EPOCH_VERSION;

    use super::*;
    use crate::testing::leaf_chain;

    #[tokio::test]
    #[test_log::test]
    async fn test_header_proof_valid() {
        let leaves = leaf_chain(0..=3, EPOCH_VERSION).await;

        // Use an appendable `MerkleTree` rather than a `BlockMerkleTree` (which is a
        // `LightweightMerkleTree`) so we can look up paths for previously inserted elements.
        let mut mt = SHA3MerkleTree::new(BLOCK_MERKLE_TREE_HEIGHT);
        for (root, leaf) in leaves.iter().enumerate() {
            for (height, expected) in leaves.iter().enumerate().take(root) {
                let proof = mt.lookup(height as u64).expect_ok().unwrap().1;
                let header = expected.header();
                let proof = HeaderProof::new(header.clone(), proof);
                assert_eq!(proof.verify_ref(mt.commitment()).unwrap(), header);
                let at = height as u64;
                proof.clone().verify_at_height(mt.commitment(), at).unwrap();
                proof
                    .clone()
                    .verify_at_height(mt.commitment(), at + 1)
                    .unwrap_err();
                assert_eq!(proof.verify(mt.commitment()).unwrap(), *header);
            }
            mt.push(leaf.block_hash()).unwrap();
        }
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_into_tree() {
        let leaves = leaf_chain(0..=30, EPOCH_VERSION).await;
        let root = |height: usize| leaves[height].header().block_merkle_tree_root();

        let mut tree = BlockMerkleTree::new(BLOCK_MERKLE_TREE_HEIGHT);
        for last in 0..30 {
            tree.push(leaves[last].block_hash()).unwrap();
            let path = tree.lookup(last as u64).expect_ok().unwrap().1;
            let proof = HeaderProof::new(leaves[last].header().clone(), path);
            proof.clone().into_tree(root(last)).unwrap_err();

            let mut extended = proof.into_tree(root(last + 1)).unwrap();
            assert_eq!(extended.commitment(), root(last + 1));
            for next in &leaves[last + 1..30] {
                extended.push(next.block_hash()).unwrap();
                assert_eq!(
                    extended.commitment(),
                    root(next.header().height() as usize + 1)
                );
            }
        }
    }

    /// The proof is from an untrusted server, so nodes that pushing would panic on are an error.
    #[tokio::test]
    #[test_log::test]
    async fn test_into_tree_malformed_proof() {
        let leaves = leaf_chain(0..=1, EPOCH_VERSION).await;
        let header = leaves[0].header();
        let root = leaves[1].header().block_merkle_tree_root();
        let tree =
            BlockMerkleTree::from_elems(Some(BLOCK_MERKLE_TREE_HEIGHT), [header.commit()]).unwrap();
        let path = tree.lookup(0).expect_ok().unwrap().1;
        HeaderProof::new(header.clone(), path.clone())
            .into_tree(root)
            .unwrap();

        let MerkleNode::Branch { value, children } = path.proof[1].clone() else {
            panic!("not a branch");
        };
        let branch = |children| MerkleNode::Branch { value, children };
        // Its value is that of an empty node, so the root does not tell the two apart.
        let no_children = Arc::new(branch(vec![]));
        for node in [
            MerkleNode::Empty,
            branch(children[..1].to_vec()),
            branch(vec![children[0].clone(), no_children.clone(), no_children]),
        ] {
            let mut path = path.clone();
            path.proof[1] = node;
            let proof = HeaderProof::new(header.clone(), path);
            let err = proof.into_tree(root).unwrap_err();
            assert!(err.to_string().contains("malformed proof"), "{err:#}");
        }

        for len in [0, 1, BLOCK_MERKLE_TREE_HEIGHT] {
            let mut path = path.clone();
            path.proof.truncate(len);
            let proof = HeaderProof::new(header.clone(), path);
            proof.into_tree(root).unwrap_err();
        }
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_header_proof_invalid_wrong_path() {
        let leaves = leaf_chain(0..=1, EPOCH_VERSION).await;
        let mt = BlockMerkleTree::from_elems(
            Some(BLOCK_MERKLE_TREE_HEIGHT),
            [leaves[0].block_hash(), leaves[1].block_hash()],
        )
        .unwrap();
        let proof = HeaderProof::new(
            leaves[0].header().clone(),
            mt.lookup(1).expect_ok().unwrap().1,
        );
        let err = proof.verify(mt.commitment()).unwrap_err();
        assert!(
            err.to_string()
                .contains("proof is not for the correct header"),
            "{err:#}"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_header_proof_invalid_wrong_height() {
        let leaf = leaf_chain(0..1, EPOCH_VERSION).await.remove(0);
        let mts = [0, 1]
            .into_iter()
            .map(|height_diff| {
                BlockMerkleTree::from_elems(
                    Some(BLOCK_MERKLE_TREE_HEIGHT + height_diff),
                    [leaf.block_hash()],
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        let proof = HeaderProof::new(
            leaf.header().clone(),
            mts[0].lookup(0).expect_ok().unwrap().1,
        );
        let err = proof.verify(mts[1].commitment()).unwrap_err();
        assert!(err.to_string().contains("malformed proof"), "{err:#}");
    }
}
