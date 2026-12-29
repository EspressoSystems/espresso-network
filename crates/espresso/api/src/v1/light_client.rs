//! V1 light-client API.

use std::{collections::HashMap, ops::Range};

use async_trait::async_trait;
use espresso_types::v0_3::StakeTableEvent;
use light_client::consensus::{
    header::HeaderProof, leaf::LeafProof, namespace::NamespaceProof, payload::PayloadProof,
};

#[derive(Debug, Clone)]
pub enum LeafQuery {
    Height(u64),
    Hash(String),
    BlockHash(String),
    PayloadHash(String),
}

#[derive(Debug, Clone)]
pub enum HeaderQuery {
    Height(u64),
    Hash(String),
    PayloadHash(String),
}

#[async_trait]
pub trait LightClientApi {
    /// A proof that the leaf is finalized.
    ///
    /// `finalized` is a height the client already trusts. `inclusion` says that the client accepts a
    /// [`FinalityProof::Inclusion`], and that it wants a proof relative to `finalized` wherever
    /// hashes alone give one.
    ///
    /// [`FinalityProof::Inclusion`]: light_client::consensus::leaf::FinalityProof::Inclusion
    async fn get_leaf_proof(
        &self,
        query: LeafQuery,
        finalized: Option<u64>,
        inclusion: bool,
    ) -> anyhow::Result<LeafProof>;

    async fn get_header_proof(
        &self,
        root: u64,
        requested: HeaderQuery,
    ) -> anyhow::Result<HeaderProof>;

    async fn get_light_client_stake_table(
        &self,
        epoch: u64,
    ) -> anyhow::Result<Vec<StakeTableEvent>>;

    async fn get_payload_proof(&self, height: u64) -> anyhow::Result<PayloadProof>;

    async fn get_payload_proof_range(
        &self,
        start: u64,
        end: u64,
    ) -> anyhow::Result<Vec<PayloadProof>>;

    /// Payload proofs for a set of `(from, until)` half-open height ranges, which need not be
    /// contiguous.
    ///
    /// A node catching up over a fragmented set of heights would otherwise pay a round trip per
    /// run. The proofs are the same ones the range endpoint returns, in ascending height order.
    async fn get_payload_proof_ranges(
        &self,
        ranges: Vec<Range<u64>>,
    ) -> anyhow::Result<Vec<PayloadProof>>;

    async fn get_lc_namespace_proof(
        &self,
        height: u64,
        namespace: u64,
    ) -> anyhow::Result<NamespaceProof>;

    async fn get_lc_namespace_proof_range(
        &self,
        start: u64,
        end: u64,
        namespace: u64,
    ) -> anyhow::Result<Vec<NamespaceProof>>;

    /// `namespaces` is the raw `TaggedBase64`-encoded path segment produced by the light-client
    /// client (tag `NS`, wrapping a JSON `Vec<u64>`); decoding it is left to the implementation
    /// so this crate does not need a `tagged-base64` dependency.
    async fn get_lc_namespaces_proof_range(
        &self,
        start: u64,
        end: u64,
        namespaces: String,
    ) -> anyhow::Result<Vec<HashMap<u64, NamespaceProof>>>;
}
