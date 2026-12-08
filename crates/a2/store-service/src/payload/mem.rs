//! Payload records in memory.

use std::{
    collections::{BTreeSet, HashMap},
    time::SystemTime,
};

use async_trait::async_trait;
use futures::future::BoxFuture;
use hotshot_types::data::{BlockNumber, VidCommitment};
use tokio::sync::Mutex;

use super::records::{PayloadRecord, Records};

/// Payload records in memory.
///
/// One lock covers everything, also while an expiry deletes a payload, so that a touch waits for
/// it.
#[derive(Debug, Default)]
pub(crate) struct Mem {
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    /// Each record with the time it was last in use.
    records: HashMap<VidCommitment, (u64, PayloadRecord)>,

    waiting: BTreeSet<(VidCommitment, BlockNumber)>,
}

#[async_trait]
impl Records for Mem {
    async fn touch(
        &self,
        commitment: &VidCommitment,
        update: &PayloadRecord,
    ) -> anyhow::Result<()> {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let mut state = self.state.lock().await;
        let (used, record) = state.records.entry(*commitment).or_default();
        *used = (*used).max(now);
        record.info = record.info.or(update.info);
        if record.index.is_none() {
            record.index = update.index.clone();
        }
        record.stored |= update.stored;
        Ok(())
    }

    async fn record(&self, commitment: &VidCommitment) -> anyhow::Result<Option<PayloadRecord>> {
        let state = self.state.lock().await;
        Ok(state
            .records
            .get(commitment)
            .map(|(_, record)| record.clone()))
    }

    async fn wait(&self, commitment: &VidCommitment, height: BlockNumber) -> anyhow::Result<()> {
        self.state
            .lock()
            .await
            .waiting
            .insert((*commitment, height));
        Ok(())
    }

    async fn waiting(&self, commitment: &VidCommitment) -> anyhow::Result<Vec<BlockNumber>> {
        let state = self.state.lock().await;
        let heights = state
            .waiting
            .iter()
            .filter(|(waiting, _)| waiting == commitment);
        Ok(heights.map(|(_, height)| *height).collect())
    }

    async fn unwait(
        &self,
        commitment: &VidCommitment,
        heights: &[BlockNumber],
    ) -> anyhow::Result<()> {
        let mut state = self.state.lock().await;
        for height in heights {
            state.waiting.remove(&(*commitment, *height));
        }
        Ok(())
    }

    async fn unwait_below(&self, height: BlockNumber) -> anyhow::Result<()> {
        let mut state = self.state.lock().await;
        state.waiting.retain(|(_, waiting)| *waiting >= height);
        Ok(())
    }

    async fn unindexed(
        &self,
        after: Option<&VidCommitment>,
        limit: usize,
    ) -> anyhow::Result<Vec<(VidCommitment, BlockNumber)>> {
        let state = self.state.lock().await;
        let mut found: Vec<(VidCommitment, BlockNumber)> = Vec::new();
        for (commitment, height) in &state.waiting {
            let unindexed = matches!(
                state.records.get(commitment),
                Some((_, record)) if record.stored && record.index.is_none()
            );
            let new = found.last().is_none_or(|(last, _)| last != commitment);
            if unindexed && new && after.is_none_or(|after| commitment > after) {
                found.push((*commitment, *height));
            }
            if found.len() == limit {
                break;
            }
        }
        Ok(found)
    }

    async fn unused(&self, time: u64, limit: usize) -> anyhow::Result<Vec<VidCommitment>> {
        let state = self.state.lock().await;
        let mut unused: Vec<_> = state
            .records
            .iter()
            .filter(|(_, (used, _))| *used < time)
            .map(|(commitment, (used, _))| (*used, *commitment))
            .collect();
        unused.sort();
        Ok(unused
            .into_iter()
            .take(limit)
            .map(|(_, commitment)| commitment)
            .collect())
    }

    async fn expire(
        &self,
        commitment: &VidCommitment,
        time: u64,
        delete: BoxFuture<'_, anyhow::Result<bool>>,
    ) -> anyhow::Result<bool> {
        let mut state = self.state.lock().await;
        if !matches!(state.records.get(commitment), Some((used, _)) if *used < time) {
            return Ok(false);
        }
        if !delete.await? {
            drop(state);
            self.touch(commitment, &PayloadRecord::default()).await?;
            return Ok(false);
        }
        state.records.remove(commitment);
        state.waiting.retain(|(waiting, _)| waiting != commitment);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn conforms() {
        super::super::conformance::conformance(|| async { Mem::default() }).await;
    }
}
