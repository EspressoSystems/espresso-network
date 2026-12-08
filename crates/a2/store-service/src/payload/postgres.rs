//! Payload records in Postgres, which several processes can share.
//!
//! Times of use are the database's, so the clocks of the processes do not matter for them.

use async_trait::async_trait;
use futures::future::BoxFuture;
use hotshot_types::data::{BlockNumber, VidCommitment};
use sqlx::PgPool;
use store_api::encoding::{decode, encode};

use super::records::{PayloadRecord, Records};

/// The advisory lock that orders the migrations of processes that start together.
///
/// It is `payload` in ASCII, in the space of 64-bit keys.
const LOCK: i64 = 0x70_6179_6c6f_6164;

/// The table in which refinery records the migrations applied.
const MIGRATIONS_TABLE: &str = "payload_migrations";

/// The migrations of the tables, in order.
///
/// They must stay quick and touch only the schema: they run before the store can be used.
const MIGRATIONS: &[(&str, &str)] = &[(
    "V1__init",
    include_str!("../../migrations/postgres/payload/V1__init.sql"),
)];

/// The current time of the database, in seconds since the Unix epoch.
const NOW: &str = "extract(epoch FROM now())::BIGINT";

#[derive(Debug)]
pub(crate) struct Postgres {
    pool: PgPool,
}

impl Postgres {
    /// The records in the tables `payload_*` of the database of `pool`.
    ///
    /// This applies the [`MIGRATIONS`] the database lacks. A database with migrations this binary
    /// does not know is refused.
    pub(crate) async fn new(pool: PgPool) -> anyhow::Result<Self> {
        sqlx_refinery::migrate(&pool, LOCK, MIGRATIONS_TABLE, MIGRATIONS).await?;
        Ok(Self { pool })
    }
}

#[async_trait]
impl Records for Postgres {
    async fn touch(
        &self,
        commitment: &VidCommitment,
        update: &PayloadRecord,
    ) -> anyhow::Result<()> {
        let info = update.info.as_ref().map(encode).transpose()?;
        let index = update.index.as_ref().map(encode).transpose()?;
        // Waits for the row lock of an expiry under way. Once that commits, the row is gone and
        // this inserts it anew.
        sqlx::query(&format!(
            "INSERT INTO payload_records (commitment, used, info, payload_index, stored)
             VALUES ($1, {NOW}, $2, $3, $4)
             ON CONFLICT (commitment) DO UPDATE SET
               used = GREATEST(payload_records.used, EXCLUDED.used),
               info = COALESCE(payload_records.info, EXCLUDED.info),
               payload_index = COALESCE(payload_records.payload_index, EXCLUDED.payload_index),
               stored = payload_records.stored OR EXCLUDED.stored"
        ))
        .bind(commitment.to_string())
        .bind(info.as_deref())
        .bind(index.as_deref())
        .bind(update.stored)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn record(&self, commitment: &VidCommitment) -> anyhow::Result<Option<PayloadRecord>> {
        let row: Option<(Option<Vec<u8>>, Option<Vec<u8>>, bool)> = sqlx::query_as(
            "SELECT info, payload_index, stored FROM payload_records WHERE commitment = $1",
        )
        .bind(commitment.to_string())
        .fetch_optional(&self.pool)
        .await?;
        let Some((info, index, stored)) = row else {
            return Ok(None);
        };
        Ok(Some(PayloadRecord {
            info: info.as_deref().map(decode).transpose()?,
            index: index.as_deref().map(decode).transpose()?,
            stored,
        }))
    }

    async fn wait(&self, commitment: &VidCommitment, height: BlockNumber) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO payload_waiting (commitment, height) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(commitment.to_string())
        .bind(i64::try_from(*height)?)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn waiting(&self, commitment: &VidCommitment) -> anyhow::Result<Vec<BlockNumber>> {
        let heights: Vec<i64> =
            sqlx::query_scalar("SELECT height FROM payload_waiting WHERE commitment = $1")
                .bind(commitment.to_string())
                .fetch_all(&self.pool)
                .await?;
        heights
            .into_iter()
            .map(|height| Ok(BlockNumber::new(u64::try_from(height)?)))
            .collect()
    }

    async fn unwait(
        &self,
        commitment: &VidCommitment,
        heights: &[BlockNumber],
    ) -> anyhow::Result<()> {
        let heights = heights
            .iter()
            .map(|height| i64::try_from(**height))
            .collect::<Result<Vec<_>, _>>()?;
        sqlx::query("DELETE FROM payload_waiting WHERE commitment = $1 AND height = ANY($2)")
            .bind(commitment.to_string())
            .bind(&heights)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn unwait_below(&self, height: BlockNumber) -> anyhow::Result<()> {
        let height = i64::try_from(*height).unwrap_or(i64::MAX);
        sqlx::query("DELETE FROM payload_waiting WHERE height < $1")
            .bind(height)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn unindexed(
        &self,
        after: Option<&VidCommitment>,
        limit: usize,
    ) -> anyhow::Result<Vec<(VidCommitment, BlockNumber)>> {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT DISTINCT ON (r.commitment) r.commitment, w.height
               FROM payload_records r JOIN payload_waiting w ON w.commitment = r.commitment
              WHERE r.stored AND r.payload_index IS NULL
                AND ($1::TEXT IS NULL OR r.commitment > $1)
              ORDER BY r.commitment, w.height
              LIMIT $2",
        )
        .bind(after.map(ToString::to_string))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(commitment, height)| {
                Ok((
                    commitment.parse()?,
                    BlockNumber::new(u64::try_from(height)?),
                ))
            })
            .collect()
    }

    async fn unused(&self, time: u64, limit: usize) -> anyhow::Result<Vec<VidCommitment>> {
        let commitments: Vec<String> = sqlx::query_scalar(
            "SELECT commitment FROM payload_records WHERE used < $1 ORDER BY used LIMIT $2",
        )
        .bind(i64::try_from(time).unwrap_or(i64::MAX))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await?;
        commitments
            .iter()
            .map(|commitment| Ok(commitment.parse()?))
            .collect()
    }

    async fn expire(
        &self,
        commitment: &VidCommitment,
        time: u64,
        delete: BoxFuture<'_, anyhow::Result<bool>>,
    ) -> anyhow::Result<bool> {
        let key = commitment.to_string();
        let mut tx = self.pool.begin().await?;
        let unused: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM payload_records WHERE commitment = $1 AND used < $2 FOR UPDATE",
        )
        .bind(&key)
        .bind(i64::try_from(time).unwrap_or(i64::MAX))
        .fetch_optional(&mut *tx)
        .await?;
        if unused.is_none() {
            return Ok(false);
        }
        if !delete.await? {
            sqlx::query(&format!(
                "UPDATE payload_records SET used = GREATEST(used, {NOW}) WHERE commitment = $1"
            ))
            .bind(&key)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(false);
        }
        for sql in [
            "DELETE FROM payload_records WHERE commitment = $1",
            "DELETE FROM payload_waiting WHERE commitment = $1",
        ] {
            sqlx::query(sql).bind(&key).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmp_postgres::TmpPostgres;

    #[tokio::test]
    async fn conforms() {
        let db = TmpPostgres::init().await;
        let mut n = 0;
        super::super::conformance::conformance(|| {
            n += 1;
            let db = &db;
            async move { Postgres::new(db.fresh_pool(n).await).await.unwrap() }
        })
        .await;
    }

    /// A touch waits for an expiry under way, and then records the payload anew.
    #[tokio::test]
    async fn a_touch_waits_for_an_expiry() {
        let db = TmpPostgres::init().await;
        let records = Postgres::new(db.pool().await).await.unwrap();
        let commitment = crate::chain::conformance::payload_commitment(1);
        records
            .touch(&commitment, &PayloadRecord::default())
            .await
            .unwrap();
        let (deleting, deleted) = tokio::sync::oneshot::channel::<()>();
        let later = u64::MAX >> 1;
        let expiry = records.expire(
            &commitment,
            later,
            Box::pin(async move {
                deleted.await.unwrap();
                Ok(true)
            }),
        );
        let info = PayloadRecord {
            info: Some(store_api::PayloadInfo {
                blake3: [1; 32],
                size: 1,
                num_transactions: 0,
            }),
            ..Default::default()
        };
        let wait = || tokio::time::sleep(std::time::Duration::from_millis(200));
        let (expired, (touched, _)) = tokio::join!(expiry, async {
            // The expiry holds the record now. Had the touch not waited for it, the expiry would
            // delete what the touch wrote.
            wait().await;
            tokio::join!(records.touch(&commitment, &info), async {
                wait().await;
                let _ = deleting.send(());
            })
        });
        assert!(expired.unwrap());
        touched.unwrap();
        assert_eq!(records.record(&commitment).await.unwrap(), Some(info));
    }
}
