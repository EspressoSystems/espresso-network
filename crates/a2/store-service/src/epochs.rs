//! What consensus sends about each epoch besides the chain.
//!
//! Consensus sends the stake table of each epoch, and the service records the validators signed
//! for an epoch, with the decide log. The store keeps the stake tables until it is told to forget
//! those of old epochs, and the service records of the latest [`RETAINED_EPOCHS`] epochs.
//!
//! The node sends an epoch's records again whenever it holds more, each time to whichever store
//! service takes them, so they can arrive out of order. The store therefore joins the records it
//! gets with those it holds, keeping of each validator the records with its highest sequence
//! number.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use async_trait::async_trait;
use bytes::Bytes;
use consensus_api::discovery::{InvalidRecord, ServiceRecord, SignedServiceRecord};
use espresso_types::SeqTypes;
use hotshot_types::{PeerConfig, data::EpochNumber, traits::signature_key::SignatureKey};
use membership::RETAINED_EPOCHS;
use store_api::encoding::{decode, encode};

use crate::with_causes;

mod mem;
#[cfg(feature = "postgres")]
mod postgres;
#[cfg(feature = "sqlite")]
mod sqlite;

/// The stake tables and service records consensus sent, in memory, in Postgres or in SQLite.
///
/// Clones share them.
#[derive(Clone)]
pub struct EpochStore {
    backend: Arc<dyn Backend>,
}

impl std::fmt::Debug for EpochStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EpochStore").finish_non_exhaustive()
    }
}

impl EpochStore {
    /// A store in memory.
    pub fn memory() -> Self {
        Self {
            backend: Arc::new(mem::Mem::default()),
        }
    }

    /// A store in the tables `epoch_*` of the Postgres database of `pool`.
    ///
    /// This creates the tables if they do not exist yet. Several processes can share them.
    #[cfg(feature = "postgres")]
    pub async fn postgres(pool: sqlx::PgPool) -> anyhow::Result<Self> {
        Ok(Self {
            backend: Arc::new(postgres::Postgres::new(pool).await?),
        })
    }

    /// A store in the tables `epoch_*` of the SQLite database of `pool`; see
    /// [`crate::sqlite::pool`].
    ///
    /// This creates the tables if they do not exist yet. Only this process may use them.
    #[cfg(feature = "sqlite")]
    pub async fn sqlite(pool: sqlx::SqlitePool) -> anyhow::Result<Self> {
        Ok(Self {
            backend: Arc::new(sqlite::Sqlite::new(pool).await?),
        })
    }

    /// The stake table of `epoch`.
    pub async fn stake_table(
        &self,
        epoch: EpochNumber,
    ) -> anyhow::Result<Option<Vec<PeerConfig<SeqTypes>>>> {
        let table = self.backend.stake_table(*epoch).await?;
        table.map(|table| decode(&table)).transpose()
    }

    /// The service records of `epoch`, or of the latest epoch with records, with that epoch.
    pub async fn service_records(
        &self,
        epoch: Option<EpochNumber>,
    ) -> anyhow::Result<Option<(EpochNumber, Vec<Bytes>)>> {
        let records = self
            .backend
            .service_records(epoch.map(|epoch| *epoch))
            .await?;
        Ok(records.map(|(epoch, records)| (EpochNumber::new(epoch), records)))
    }

    /// Stores the stake table of `epoch`, replacing the one stored.
    pub async fn save_stake_table(
        &self,
        epoch: EpochNumber,
        table: &[PeerConfig<SeqTypes>],
    ) -> anyhow::Result<()> {
        self.backend
            .put_stake_table(*epoch, encode(&table.to_vec())?)
            .await
    }

    /// Forgets the stake tables of the epochs before `epoch`.
    pub async fn forget_stake_tables_before(&self, epoch: EpochNumber) -> anyhow::Result<()> {
        self.backend.delete_stake_tables_before(*epoch).await
    }

    /// Joins the service records of `epoch`, each an encoded `SignedServiceRecord`, with those
    /// stored, as [`merge`] does.
    ///
    /// It forgets the records of the epochs [`RETAINED_EPOCHS`] or more before `epoch`.
    pub async fn save_service_records(
        &self,
        epoch: EpochNumber,
        records: Vec<Bytes>,
    ) -> anyhow::Result<()> {
        let keep_from = (*epoch + 1).saturating_sub(RETAINED_EPOCHS);
        self.backend
            .add_service_records(*epoch, records, keep_from)
            .await
    }
}

/// The records of `epoch` to keep of `held` and `new`: of each validator, those with its highest
/// sequence number.
///
/// Records of one validator with the same sequence number are all kept. A record that does not
/// decode, or is of another epoch, is left out.
fn merge(epoch: u64, held: Vec<Bytes>, new: Vec<Bytes>) -> Vec<Bytes> {
    let mut kept: BTreeMap<Vec<u8>, (u64, BTreeSet<Bytes>)> = BTreeMap::new();
    for bytes in held.into_iter().chain(new) {
        let decoded = SignedServiceRecord::<SeqTypes>::decode(&bytes).and_then(|signed| {
            let record = ServiceRecord::decode(&signed.record)?;
            Ok::<_, InvalidRecord>((signed.signer.to_bytes(), record))
        });
        let (signer, record) = match decoded {
            Ok(decoded) => decoded,
            Err(err) => {
                tracing::warn!(
                    epoch,
                    err = %with_causes(&err),
                    "ignoring a service record that does not decode",
                );
                continue;
            },
        };
        if *record.epoch != epoch {
            tracing::warn!(
                epoch,
                record = *record.epoch,
                "ignoring a record of another epoch"
            );
            continue;
        }
        let (sequence, records) = kept
            .entry(signer)
            .or_insert_with(|| (record.sequence, BTreeSet::new()));
        match record.sequence.cmp(sequence) {
            Ordering::Less => {},
            Ordering::Equal => {
                records.insert(bytes);
            },
            Ordering::Greater => {
                *sequence = record.sequence;
                *records = BTreeSet::from([bytes]);
            },
        }
    }
    kept.into_values()
        .flat_map(|(_, records)| records)
        .collect()
}

/// Where an [`EpochStore`] keeps its data.
#[async_trait]
trait Backend: Send + Sync + 'static {
    async fn stake_table(&self, epoch: u64) -> anyhow::Result<Option<Bytes>>;

    /// The records of `epoch`, or of the latest epoch with records.
    async fn service_records(
        &self,
        epoch: Option<u64>,
    ) -> anyhow::Result<Option<(u64, Vec<Bytes>)>>;

    async fn put_stake_table(&self, epoch: u64, table: Bytes) -> anyhow::Result<()>;

    async fn delete_stake_tables_before(&self, epoch: u64) -> anyhow::Result<()>;

    /// Joins `records` with those of `epoch`, as [`merge`] does, and forgets the records of the
    /// epochs before `keep_from`.
    ///
    /// An epoch left without records is not stored.
    async fn add_service_records(
        &self,
        epoch: u64,
        records: Vec<Bytes>,
        keep_from: u64,
    ) -> anyhow::Result<()>;
}

#[cfg(test)]
pub(crate) mod tests {
    use consensus_api::discovery::signing_bytes;
    use espresso_types::PubKey;

    use super::*;

    /// Runs every check on a new empty store from `fresh()`.
    pub(crate) async fn conformance<F: Future<Output = EpochStore>>(mut fresh: impl FnMut() -> F) {
        keeps_stake_tables(fresh().await).await;
        keeps_the_records_of_the_latest_epochs(fresh().await).await;
        keeps_the_newest_records_of_each_validator(fresh().await).await;
    }

    /// The service record of `epoch` that validator `validator` signed with `sequence`, naming
    /// `host`.
    pub(crate) fn signed_record(epoch: u64, validator: u64, sequence: u64, host: &str) -> Bytes {
        let (public, private) = PubKey::generated_from_seed_indexed([0; 32], validator);
        let record = ServiceRecord {
            epoch: EpochNumber::new(epoch),
            api_url: format!("http://{host}/").parse().unwrap(),
            sequence,
            api_key: None,
        };
        let record = record.encode();
        let signature = PubKey::sign(&private, &signing_bytes(&record), public.scheme()).unwrap();
        SignedServiceRecord::<SeqTypes> {
            record,
            signer: public,
            signature,
        }
        .encode()
    }

    #[tokio::test]
    async fn conforms() {
        conformance(|| async { EpochStore::memory() }).await;
    }

    /// Stake tables are kept until those of the epochs before a given one are forgotten.
    async fn keeps_stake_tables(store: EpochStore) {
        let table: Vec<PeerConfig<SeqTypes>> = Vec::new();
        let epoch = EpochNumber::new(3);
        store.save_stake_table(epoch, &table).await.unwrap();
        assert_eq!(store.stake_table(epoch).await.unwrap(), Some(table.clone()));
        assert_eq!(store.stake_table(epoch + 1).await.unwrap(), None);

        store.save_stake_table(epoch + 2, &table).await.unwrap();
        store.forget_stake_tables_before(epoch + 1).await.unwrap();
        assert_eq!(store.stake_table(epoch).await.unwrap(), None);
        assert_eq!(store.stake_table(epoch + 2).await.unwrap(), Some(table));
    }

    async fn keeps_the_records_of_the_latest_epochs(store: EpochStore) {
        assert_eq!(store.service_records(None).await.unwrap(), None);
        let first = EpochNumber::new(1);
        let old = signed_record(1, 0, 1, "old");
        store
            .save_service_records(first, vec![old.clone()])
            .await
            .unwrap();
        let held = Some((first, vec![old]));
        assert_eq!(store.service_records(Some(first)).await.unwrap(), held);

        let later = EpochNumber::new(1 + RETAINED_EPOCHS);
        let new = signed_record(*later, 0, 1, "new");
        store
            .save_service_records(later, vec![new.clone()])
            .await
            .unwrap();
        let latest = Some((later, vec![new]));
        assert_eq!(store.service_records(None).await.unwrap(), latest);
        assert_eq!(store.service_records(Some(first)).await.unwrap(), None);

        // An epoch without valid records is not stored, so the latest stays the latest.
        let garbage = vec![Bytes::from_static(b"garbage")];
        store
            .save_service_records(later + 1, garbage)
            .await
            .unwrap();
        assert_eq!(store.service_records(None).await.unwrap(), latest);
    }

    async fn keeps_the_newest_records_of_each_validator(store: EpochStore) {
        let epoch = EpochNumber::new(4);
        let saved = async |records: Vec<Bytes>| {
            store.save_service_records(epoch, records).await.unwrap();
            let (_, held) = store.service_records(Some(epoch)).await.unwrap().unwrap();
            held.into_iter().collect::<BTreeSet<_>>()
        };
        let a1 = signed_record(4, 0, 1, "a1");
        let a2 = signed_record(4, 0, 2, "a2");
        let a2_other = signed_record(4, 0, 2, "a2-other");
        let b1 = signed_record(4, 1, 1, "b1");
        let of_another_epoch = signed_record(5, 1, 9, "b9");

        assert_eq!(saved(vec![a2.clone()]).await, BTreeSet::from([a2.clone()]));
        // An older record, as from a service that wrote last with an earlier set, is dropped.
        assert_eq!(
            saved(vec![a1, b1.clone()]).await,
            BTreeSet::from([a2.clone(), b1.clone()])
        );
        // Records with the same sequence number are joined.
        let joined = BTreeSet::from([a2.clone(), a2_other.clone(), b1.clone()]);
        assert_eq!(saved(vec![a2_other, of_another_epoch]).await, joined);
        assert_eq!(saved(vec![a2]).await, joined);
    }
}
