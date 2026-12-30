// Copyright (c) 2022 Espresso Systems (espressosys.com)
// This file is part of the HotShot Query Service library.
//
// This program is free software: you can redistribute it and/or modify it under the terms of the GNU
// General Public License as published by the Free Software Foundation, either version 3 of the
// License, or (at your option) any later version.
// This program is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without
// even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU
// General Public License for more details.
// You should have received a copy of the GNU General Public License along with this program. If not,
// see <https://www.gnu.org/licenses/>.

//! The signatures of stored SLH-DSA certificates.
//!
//! The JSON of a leaf or a cert2 holds its certificates in digest form, and the
//! `certificate_signatures` table holds the signatures. So a node drops the signatures of old
//! certificates with a `DELETE`, without rewriting the JSON.

use anyhow::Context;
use hotshot_types::{
    data::{digest_form::HasDigestForm, strip::StripSignatures},
    simple_certificate::Certificate2,
    slh_dsa::{SignaturesDigest, StrippedSignatures},
    traits::node_implementation::NodeType,
};

use super::{
    super::transaction::{Prune, Transaction, TransactionMode, Write, query, query_as},
    DecodeError,
};
#[cfg(doc)]
use crate::data_source::storage::AvailabilityStorage;
use crate::{QueryResult, availability::LeafQueryData, types::HeightIndexed};

/// The table whose row holds a certificate in digest form.
#[derive(Clone, Copy, Debug)]
pub(in crate::data_source::storage::sql) enum CertificateSource {
    Leaf,
    Cert2,
}

impl CertificateSource {
    fn table(self) -> &'static str {
        match self {
            Self::Leaf => "leaf2",
            Self::Cert2 => "cert2",
        }
    }
}

impl Transaction<Write> {
    /// Stores the signatures removed from the certificates in the row of `source` at `height`.
    pub(in crate::data_source::storage::sql) async fn insert_signatures(
        &mut self,
        height: u64,
        source: CertificateSource,
        signatures: StrippedSignatures,
    ) -> anyhow::Result<()> {
        // One statement for each certificate, as its signatures can be megabytes and Postgres
        // limits a message to 1 GB. The digest names the bytes, so a row that exists has the same
        // ones unless it is damaged, and only then is it written again.
        for (digest, signatures) in signatures {
            query(
                "INSERT INTO certificate_signatures (height, source, digest, signatures)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (height, source, digest) DO UPDATE
                 SET signatures = excluded.signatures
                 WHERE certificate_signatures.signatures <> excluded.signatures",
            )
            .bind(height as i64)
            .bind(source.table())
            .bind(digest.0.to_vec())
            .bind(signatures)
            .execute(self.as_mut())
            .await
            .with_context(|| format!("inserting {source:?} signatures at height {height}"))?;
        }
        Ok(())
    }
}

impl<Mode: TransactionMode> Transaction<Mode> {
    /// `leaf`, as read from its row, with the signatures this node still has.
    ///
    /// [`get_leaf`](AvailabilityStorage::get_leaf) returns a leaf like this, and the range reads
    /// return it in digest form. The QC stays in digest form, as its signatures are never stored.
    /// If signatures are damaged, the whole leaf stays in digest form, as most readers need only
    /// its hash.
    pub(super) async fn restore_leaf_signatures<Types: NodeType>(
        &mut self,
        leaf: LeafQueryData<Types>,
    ) -> QueryResult<LeafQueryData<Types>> {
        let height = leaf.height();
        let LeafQueryData { leaf, qc } = leaf;
        let restored = self
            .restore_signatures(height, CertificateSource::Leaf, &leaf)
            .await?;
        Ok(LeafQueryData {
            leaf: restored.unwrap_or(leaf),
            qc,
        })
    }

    /// `cert2`, as read from its row at `height`, with its signatures if this node still has them.
    ///
    /// `None` if they are damaged: without them it proves nothing, and one that counts as missing
    /// is fetched from a peer, which repairs it.
    pub(super) async fn restore_cert2_signatures<Types: NodeType>(
        &mut self,
        height: u64,
        cert2: Certificate2<Types>,
    ) -> QueryResult<Option<Certificate2<Types>>> {
        self.restore_signatures(height, CertificateSource::Cert2, &cert2)
            .await
    }

    /// `value`, as read from the row of `source` at `height`, with the signatures this node still
    /// has, or `None` if they are damaged. A certificate whose signatures are gone stays in digest
    /// form.
    async fn restore_signatures<T: StripSignatures + HasDigestForm + Clone>(
        &mut self,
        height: u64,
        source: CertificateSource,
        value: &T,
    ) -> QueryResult<Option<T>> {
        let value = value.clone();
        if !value.has_digest_form() {
            return Ok(Some(value));
        }
        let signatures = self.load_signatures(height, source).await?;
        let restored = value.restore_signatures(&signatures);
        Ok(restored
            .inspect_err(|err| {
                tracing::error!(height, ?source, "stored signatures are damaged: {err:#}")
            })
            .ok())
    }

    pub(in crate::data_source::storage::sql) async fn load_signatures(
        &mut self,
        height: u64,
        source: CertificateSource,
    ) -> QueryResult<StrippedSignatures> {
        let rows: Vec<(Vec<u8>, Vec<u8>)> = query_as(
            "SELECT digest, signatures FROM certificate_signatures
             WHERE height = $1 AND source = $2",
        )
        .bind(height as i64)
        .bind(source.table())
        .fetch_all(self.as_mut())
        .await?;
        rows.into_iter()
            .map(|(digest, signatures)| {
                let digest = <[u8; 32]>::try_from(digest.as_slice())
                    .decode_error("malformed signatures digest")?;
                Ok((SignaturesDigest(digest), signatures))
            })
            .collect()
    }
}

impl Transaction<Prune> {
    /// Deletes the signatures of every certificate at or below `height`.
    pub(in crate::data_source::storage::sql) async fn delete_signatures(
        &mut self,
        height: u64,
    ) -> anyhow::Result<()> {
        let res = query("DELETE FROM certificate_signatures WHERE height <= $1")
            .bind(height as i64)
            .execute(self.as_mut())
            .await
            .context("deleting certificate signatures")?;
        tracing::debug!(
            rows_affected = res.rows_affected(),
            "pruned certificate signatures"
        );
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use committable::Committable;
    use hotshot_types::{consensus_signature::ConsensusQc, traits::signature_key::SchemeId};
    use pretty_assertions::assert_eq;
    use serde_json::Value;

    use super::{
        super::super::{SqlStorage, testing::TmpDb, transaction::Read},
        *,
    };
    use crate::{
        availability::LeafId,
        data_source::{
            Transaction as _, VersionedDataSource,
            storage::{
                AvailabilityStorage, NodeStorage, StorageConnectionType, UpdateAvailabilityStorage,
                pruning::{PrunedHeightStorage, StrippedHeight},
            },
        },
        testing::{
            chain::{EPOCH_HEIGHT, MockChain, NUM_NODES},
            mocks::MockTypes,
        },
    };

    /// The tip of the test chains. The leaves from 2 on carry two signed certificates each.
    const TIP: u64 = 3;

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_slh_dsa_leaves_and_cert2s_round_trip() {
        let db = TmpDb::init().await;
        let (storage, chain) = storage_with_chain(&db, SchemeId::SlhDsa).await;

        let mut tx = storage.read().await.unwrap();
        for block in chain.blocks() {
            let expected = as_read(&block.leaf);
            assert_eq!(expected.leaf(), block.leaf.leaf());
            let height = block.height();

            let leaf: LeafQueryData<MockTypes> =
                tx.get_leaf(LeafId::Number(height as usize)).await.unwrap();
            assert_eq!(leaf, expected);
            let leaf = tx.get_leaf(LeafId::Hash(expected.hash())).await.unwrap();
            assert_eq!(leaf, expected);

            let cert2 = tx.load_cert2(height).await.unwrap();
            assert_eq!(cert2, chain.cert2(block));
        }
        let earliest = tx.load_earliest_cert2(0).await.unwrap();
        assert_eq!(earliest, chain.cert2(&chain.blocks()[1]));
    }

    /// A range read leaves out signatures that are there, and a caller can restore them.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_leaf_ranges_are_in_digest_form() {
        let db = TmpDb::init().await;
        let (storage, chain) = storage_with_chain(&db, SchemeId::SlhDsa).await;

        let mut tx = storage.read().await.unwrap();
        let expected = chain
            .blocks()
            .iter()
            .map(|block| block.leaf.clone().into_digest_form())
            .collect::<Vec<_>>();
        assert_eq!(leaf_range(&mut tx).await, expected);
        assert_eq!(leaf_ranges(&mut tx).await, expected);
        for (block, leaf) in chain.blocks().iter().zip(expected) {
            assert_eq!(leaf.hash(), block.leaf.hash());
            let restored = tx.restore_leaf_signatures(leaf).await.unwrap();
            assert_eq!(restored, as_read(&block.leaf));
        }
    }

    /// A range read returns the digest form even of a row that holds whole certificates.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_leaf_ranges_of_whole_rows_are_in_digest_form() {
        let db = TmpDb::init().await;
        let (storage, chain) = storage_with_chain(&db, SchemeId::SlhDsa).await;
        let mut tx = storage.write().await.unwrap();
        for block in chain.blocks() {
            query("UPDATE leaf2 SET leaf = $1, qc = $2 WHERE height = $3")
                .bind(serde_json::to_value(block.leaf.leaf()).unwrap())
                .bind(serde_json::to_value(block.leaf.qc()).unwrap())
                .bind(block.height() as i64)
                .execute(tx.as_mut())
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();

        let mut tx = storage.read().await.unwrap();
        let expected = chain
            .blocks()
            .iter()
            .map(|block| block.leaf.clone().into_digest_form())
            .collect::<Vec<_>>();
        assert_eq!(leaf_range(&mut tx).await, expected);
        assert_eq!(leaf_ranges(&mut tx).await, expected);
    }

    /// The rows hold the digest form, and the signatures are in the table once per row that has
    /// the certificate. Those of `leaf2.qc` are not.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_slh_dsa_rows_hold_the_digest_form() {
        let db = TmpDb::init().await;
        let (storage, chain) = storage_with_chain(&db, SchemeId::SlhDsa).await;

        let mut signatures = vec![];
        for block in chain.blocks() {
            let (leaf, removed) = block.leaf.leaf().clone().strip_signatures();
            let (qc, _) = block.leaf.qc().clone().strip_signatures();
            let row = [&serde_json::to_value(&leaf), &serde_json::to_value(&qc)]
                .map(|json| json.as_ref().unwrap().clone());
            assert_eq!(leaf_row(&storage, block.height()).await, row);
            signatures.extend(signature_rows(block.height(), "leaf2", removed));
        }
        for block in &chain.blocks()[1..] {
            let (cert2, removed) = chain.cert2(block).unwrap().strip_signatures();
            let row = serde_json::to_value(&cert2).unwrap();
            assert_eq!(cert2_row(&storage, block.height()).await, row);
            signatures.extend(signature_rows(block.height(), "cert2", removed));
        }
        // Two for each leaf from 2 on, and one for each cert2.
        assert_eq!(signatures.len() as u64, 2 * (TIP - 1) + TIP);
        signatures.sort();
        assert_eq!(all_signature_rows(&storage).await, signatures);
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_bls_rows_are_whole() {
        let db = TmpDb::init().await;
        let (storage, chain) = storage_with_chain(&db, SchemeId::Bls).await;

        for block in chain.blocks() {
            let row = [
                serde_json::to_value(block.leaf.leaf()).unwrap(),
                serde_json::to_value(block.leaf.qc()).unwrap(),
            ];
            assert_eq!(leaf_row(&storage, block.height()).await, row);
        }
        for block in &chain.blocks()[1..] {
            let cert2 = chain.cert2(block).unwrap();
            assert!(matches!(cert2.signatures, Some(ConsensusQc::Bls(..))));
            let row = serde_json::to_value(&cert2).unwrap();
            assert_eq!(cert2_row(&storage, block.height()).await, row);
        }
        assert_eq!(all_signature_rows(&storage).await, []);

        let mut tx = storage.read().await.unwrap();
        let expected = chain
            .blocks()
            .iter()
            .map(|block| block.leaf.clone())
            .collect::<Vec<_>>();
        assert_eq!(leaf_range(&mut tx).await, expected);
        let cert2 = tx.load_cert2(TIP).await.unwrap();
        assert_eq!(cert2, chain.cert2(chain.tip()));
    }

    /// Once its signatures are deleted a certificate is read in digest form, and the ones that
    /// still have theirs are read whole.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_deleted_signatures_leave_the_digest_form() {
        let db = TmpDb::init().await;
        let (storage, chain) = storage_with_chain(&db, SchemeId::SlhDsa).await;
        let block = chain.tip();
        let (_, justify_qc) = block.leaf.leaf().justify_qc().clone().strip_signatures();
        let digest = justify_qc.keys().next().unwrap().0.to_vec();

        let mut tx = storage.write().await.unwrap();
        query("DELETE FROM certificate_signatures WHERE source = 'leaf2' AND digest = $1")
            .bind(digest)
            .execute(tx.as_mut())
            .await
            .unwrap();
        query("DELETE FROM certificate_signatures WHERE source = 'cert2' AND height < $1")
            .bind(TIP as i64)
            .execute(tx.as_mut())
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let mut tx = storage.read().await.unwrap();
        let leaf: LeafQueryData<MockTypes> =
            tx.get_leaf(LeafId::Number(TIP as usize)).await.unwrap();
        assert!(leaf.leaf().justify_qc().has_digest_form());
        assert!(!leaf.leaf().has_digest_form_beside_justify_qc());
        assert_eq!(leaf.leaf().commit(), block.leaf.leaf().commit());

        let whole = chain.cert2(&chain.blocks()[1]).unwrap();
        let cert2: Certificate2<MockTypes> = tx.load_cert2(1).await.unwrap().unwrap();
        assert!(cert2.has_digest_form());
        assert_eq!(cert2.commit(), whole.commit());
        assert_eq!(tx.load_earliest_cert2(0).await.unwrap(), Some(cert2));
        let cert2 = tx.load_cert2(TIP).await.unwrap();
        assert_eq!(cert2, chain.cert2(block));
    }

    /// A peer may serve a leaf this node has in digest form. Storing it keeps the signatures.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_storing_the_digest_form_keeps_signatures() {
        let db = TmpDb::init().await;
        let (storage, chain) = storage_with_chain(&db, SchemeId::SlhDsa).await;
        let block = chain.tip();
        let stored = all_signature_rows(&storage).await;

        let (leaf, _) = block.leaf.leaf().clone().strip_signatures();
        let (cert2, _) = chain.cert2(block).unwrap().strip_signatures();
        let mut tx = storage.write().await.unwrap();
        tx.insert_leaf(&LeafQueryData::new(leaf, block.leaf.qc().clone()).unwrap())
            .await
            .unwrap();
        tx.insert_cert2(TIP, cert2).await.unwrap();
        // Nor does storing the whole leaf again fail.
        tx.insert_leaf(&block.leaf).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(all_signature_rows(&storage).await, stored);
        let mut tx = storage.read().await.unwrap();
        let leaf = tx.get_leaf(LeafId::Number(TIP as usize)).await.unwrap();
        assert_eq!(leaf, as_read(&block.leaf));
        let cert2 = tx.load_cert2(TIP).await.unwrap();
        assert_eq!(cert2, chain.cert2(block));
    }

    /// A leaf or cert2 that arrives after its height was stripped does not bring its signatures
    /// back. The cert2 of the last block of an epoch is kept, so it is still stored.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_stripped_signatures_are_not_stored_again() {
        let db = TmpDb::init().await;
        let stripped = StrippedHeight {
            first_height: 1,
            height: 2,
            epoch_height: 2,
        };
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        let mut tx = storage.write().await.unwrap();
        assert_eq!(tx.load_stripped_height().await.unwrap(), None);
        tx.save_stripped_height(stripped).await.unwrap();
        tx.commit().await.unwrap();

        let (storage, chain) = storage_with_chain(&db, SchemeId::SlhDsa).await;
        let mut tx = storage.read().await.unwrap();
        assert_eq!(tx.load_stripped_height().await.unwrap(), Some(stripped));
        let blocks = chain.blocks();
        for block in &blocks[..3] {
            let id = LeafId::Number(block.height() as usize);
            let leaf = tx.get_leaf(id).await.unwrap();
            assert_eq!(leaf, block.leaf.clone().into_digest_form());
        }
        let leaf = tx.get_leaf(LeafId::Number(3)).await.unwrap();
        assert_eq!(leaf, as_read(&blocks[3].leaf));

        assert_eq!(cert2(&mut tx, 1).await, None);
        assert_eq!(cert2(&mut tx, 2).await, chain.cert2(&blocks[2]));
        assert_eq!(cert2(&mut tx, 3).await, chain.cert2(&blocks[3]));
    }

    /// Signatures up to the stored height are gone, whatever a slower writer thinks.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_the_stripped_height_does_not_go_back() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        let stripped = |first_height, height| StrippedHeight {
            first_height,
            height,
            epoch_height: EPOCH_HEIGHT,
        };
        for (saved, stored) in [
            (stripped(11, 20), stripped(11, 20)),
            (stripped(1, 15), stripped(11, 20)),
            (stripped(21, 25), stripped(11, 25)),
        ] {
            let mut tx = storage.write().await.unwrap();
            let height = tx.save_stripped_height(saved).await.unwrap();
            assert_eq!(height, stored.height);
            tx.commit().await.unwrap();
            let mut tx = storage.read().await.unwrap();
            assert_eq!(tx.load_stripped_height().await.unwrap(), Some(stored));
        }
    }

    /// Certificates with BLS signatures are never stripped.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_bls_certificates_are_stored_below_the_stripped_height() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        let mut tx = storage.write().await.unwrap();
        tx.save_stripped_height(StrippedHeight {
            first_height: 1,
            height: TIP,
            epoch_height: EPOCH_HEIGHT,
        })
        .await
        .unwrap();
        tx.commit().await.unwrap();

        let (storage, chain) = storage_with_chain(&db, SchemeId::Bls).await;
        let mut tx = storage.read().await.unwrap();
        for block in &chain.blocks()[1..] {
            let id = LeafId::Number(block.height() as usize);
            assert_eq!(tx.get_leaf(id).await.unwrap(), block.leaf);
            assert_eq!(cert2(&mut tx, block.height()).await, chain.cert2(block));
        }
    }

    /// With damaged signatures a leaf is read in digest form, and a cert2 is missing, so that it is
    /// fetched. Storing them again repairs the rows.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_damaged_signatures_are_repaired_when_stored_again() {
        let db = TmpDb::init().await;
        let (storage, chain) = storage_with_chain(&db, SchemeId::SlhDsa).await;
        let block = chain.tip();
        let whole = chain.cert2(block).unwrap();
        let stored = all_signature_rows(&storage).await;

        let mut tx = storage.write().await.unwrap();
        query("UPDATE certificate_signatures SET signatures = $1 WHERE height = $2")
            .bind(b"other".to_vec())
            .bind(TIP as i64)
            .execute(tx.as_mut())
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let mut tx = storage.read().await.unwrap();
        let leaf: LeafQueryData<MockTypes> =
            tx.get_leaf(LeafId::Number(TIP as usize)).await.unwrap();
        assert_eq!(*leaf.leaf(), block.leaf.leaf().clone().strip_signatures().0);
        let cert2: Option<Certificate2<MockTypes>> = tx.load_cert2(TIP).await.unwrap();
        assert_eq!(cert2, None);
        drop(tx);

        let mut tx = storage.write().await.unwrap();
        tx.insert_leaf(&block.leaf).await.unwrap();
        tx.insert_cert2(TIP, whole.clone()).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(all_signature_rows(&storage).await, stored);
        let mut tx = storage.read().await.unwrap();
        let leaf = tx.get_leaf(LeafId::Number(TIP as usize)).await.unwrap();
        assert_eq!(leaf, as_read(&block.leaf));
        assert_eq!(tx.load_cert2(TIP).await.unwrap(), Some(whole));
    }

    /// A cert2 with damaged signatures is passed over, as the next one finalizes the same leaves.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_earliest_cert2_skips_damaged_signatures() {
        let db = TmpDb::init().await;
        let (storage, chain) = storage_with_chain(&db, SchemeId::SlhDsa).await;

        for (damaged, earliest) in [(1, Some(2)), (2, Some(3)), (3, None)] {
            let mut tx = storage.write().await.unwrap();
            query("UPDATE certificate_signatures SET signatures = $1 WHERE height = $2")
                .bind(b"other".to_vec())
                .bind(damaged)
                .execute(tx.as_mut())
                .await
                .unwrap();
            tx.commit().await.unwrap();

            let mut tx = storage.read().await.unwrap();
            let expected = earliest.and_then(|height: usize| chain.cert2(&chain.blocks()[height]));
            assert_eq!(tx.load_earliest_cert2(0).await.unwrap(), expected);
        }
    }

    /// Storage with the leaves and cert2s of a chain up to [`TIP`] signed with `scheme`.
    async fn storage_with_chain(db: &TmpDb, scheme: SchemeId) -> (SqlStorage, MockChain) {
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        let mut chain = MockChain::signed(NUM_NODES, EPOCH_HEIGHT, scheme).await;
        chain.push_empty(TIP as usize).await;

        let mut tx = storage.write().await.unwrap();
        tx.insert_leaf_range(chain.blocks().iter().map(|block| &block.leaf))
            .await
            .unwrap();
        for block in &chain.blocks()[1..] {
            tx.insert_cert2(block.height(), chain.cert2(block).unwrap())
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
        (storage, chain)
    }

    /// `leaf` as storage returns it while it has all signatures: only the QC is in digest form.
    fn as_read(leaf: &LeafQueryData<MockTypes>) -> LeafQueryData<MockTypes> {
        let (qc, _) = leaf.qc().clone().strip_signatures();
        LeafQueryData::new(leaf.leaf().clone(), qc).unwrap()
    }

    async fn cert2(tx: &mut Transaction<Read>, height: u64) -> Option<Certificate2<MockTypes>> {
        tx.load_cert2(height).await.unwrap()
    }

    async fn leaf_range<Mode: TransactionMode>(
        tx: &mut Transaction<Mode>,
    ) -> Vec<LeafQueryData<MockTypes>> {
        let leaves = tx.get_leaf_range(..).await.unwrap();
        leaves.into_iter().map(|leaf| leaf.unwrap()).collect()
    }

    async fn leaf_ranges<Mode: TransactionMode>(
        tx: &mut Transaction<Mode>,
    ) -> Vec<LeafQueryData<MockTypes>> {
        tx.get_leaf_ranges(&[0..1, 1..TIP + 1]).await.unwrap()
    }

    /// The columns `leaf` and `qc`.
    async fn leaf_row(storage: &SqlStorage, height: u64) -> [Value; 2] {
        let mut tx = storage.read().await.unwrap();
        let (leaf, qc) = query_as("SELECT leaf, qc FROM leaf2 WHERE height = $1")
            .bind(height as i64)
            .fetch_one(tx.as_mut())
            .await
            .unwrap();
        [leaf, qc]
    }

    async fn cert2_row(storage: &SqlStorage, height: u64) -> Value {
        let mut tx = storage.read().await.unwrap();
        let (cert2,) = query_as("SELECT data FROM cert2 WHERE height = $1")
            .bind(height as i64)
            .fetch_one(tx.as_mut())
            .await
            .unwrap();
        cert2
    }

    type SignatureRow = (i64, String, Vec<u8>, Vec<u8>);

    async fn all_signature_rows(storage: &SqlStorage) -> Vec<SignatureRow> {
        let mut tx = storage.read().await.unwrap();
        let mut rows: Vec<SignatureRow> =
            query_as("SELECT height, source, digest, signatures FROM certificate_signatures")
                .fetch_all(tx.as_mut())
                .await
                .unwrap();
        rows.sort();
        rows
    }

    fn signature_rows(
        height: u64,
        source: &'static str,
        signatures: StrippedSignatures,
    ) -> impl Iterator<Item = SignatureRow> {
        signatures.into_iter().map(move |(digest, signatures)| {
            (
                height as i64,
                source.to_string(),
                digest.0.to_vec(),
                signatures,
            )
        })
    }
}
