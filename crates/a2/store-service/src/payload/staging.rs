//! Payloads made durable on local disk before they are in the object store.
//!
//! A consensus node votes on a block only once a store service reports its payload durable, so
//! the store service stages it locally, reports it, and uploads it after. An [`Uploader`] copies
//! staged payloads to the object store, records them as stored, and deletes the staged copies. A
//! restarted uploader uploads what is still staged.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use anyhow::Context;
use bytes::BytesMut;
use hotshot_types::data::VidCommitment;
use store_api::wire::CHUNK_SIZE;
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
    time::sleep,
};

use super::{PayloadStore, records::PayloadRecord};
use crate::with_causes;

/// How long the uploader waits after a failed upload at first.
const RETRY_DELAY: Duration = Duration::from_millis(100);

/// How long the uploader waits after a failed upload at most.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Payloads this process made durable in a local directory and has not uploaded yet.
///
/// Each write stages a file of its own, `{commitment}.{write}`, which only its own upload deletes,
/// since one payload can be staged twice at once.
#[derive(Clone, Debug)]
pub(crate) struct Staging {
    dir: PathBuf,
    uploads: mpsc::UnboundedSender<String>,

    /// The number of the next write.
    ///
    /// It starts from the time the staging area was opened, so that it does not reuse the name of
    /// a file a previous run left staged.
    writes: Arc<AtomicU64>,
}

impl Staging {
    /// A staging area in `dir` for `payloads`, with the uploader that empties it.
    pub(crate) async fn open(
        dir: PathBuf,
        payloads: PayloadStore,
    ) -> anyhow::Result<(Self, Uploader)> {
        fs::create_dir_all(&dir)
            .await
            .with_context(|| format!("creating {}", dir.display()))?;
        // Before any write, which the removal of a previous run's partial writes would break.
        let leftovers = leftovers(&dir)
            .await
            .with_context(|| format!("reading the staged payloads in {}", dir.display()))?;
        let (uploads, queue) = mpsc::unbounded_channel();
        let opened = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos() as u64);
        let staging = Self {
            dir: dir.clone(),
            uploads,
            writes: Arc::new(AtomicU64::new(opened)),
        };
        let uploader = Uploader {
            dir,
            payloads,
            queue,
            leftovers,
        };
        Ok((staging, uploader))
    }

    /// A writer of the payload `commitment` to the staging directory, for its bytes in order.
    pub(crate) async fn writer(&self, commitment: &VidCommitment) -> anyhow::Result<StagedWriter> {
        let write = self.writes.fetch_add(1, Ordering::Relaxed);
        let name = format!("{commitment}.{write}");
        let partial = self.dir.join(format!(".{name}"));
        let file = fs::File::create(&partial).await?;
        Ok(StagedWriter {
            dir: self.dir.clone(),
            name,
            partial,
            file,
        })
    }

    /// Removes the staged file `name`, which is not to be uploaded.
    pub(crate) async fn discard(&self, name: &str) {
        remove(&self.dir.join(name)).await;
    }

    /// Queues the staged file `name` for upload.
    ///
    /// The payload's record says it is held before this, so that the uploader finds the record.
    pub(crate) fn queue(&self, name: String) {
        let _ = self.uploads.send(name);
    }
}

/// Writes a payload to a file of its own in the staging directory as its bytes come.
///
/// The file is staged, under its name, only once the writer finishes; until then it is a partial
/// write, which a restart removes.
pub(crate) struct StagedWriter {
    dir: PathBuf,
    name: String,
    partial: PathBuf,
    file: fs::File,
}

impl StagedWriter {
    /// Writes the next `bytes` of the payload.
    pub(crate) async fn write(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        self.file.write_all(bytes).await?;
        Ok(())
    }

    /// Stages the written payload durably.
    ///
    /// Returns the name of the staged file, for [`Staging::queue`].
    ///
    /// A writer that fails removes what it wrote.
    pub(crate) async fn finish(self) -> anyhow::Result<String> {
        if let Err(err) = self.file.sync_all().await {
            remove(&self.partial).await;
            return Err(err.into());
        }
        let staged = self.dir.join(&self.name);
        fs::rename(&self.partial, &staged).await?;
        let synced = async { fs::File::open(&self.dir).await?.sync_all().await };
        if let Err(err) = synced.await {
            remove(&staged).await;
            return Err(err.into());
        }
        Ok(self.name)
    }

    /// Gives up the payload, removing what was written of it.
    pub(crate) async fn abort(self) {
        drop(self.file);
        remove(&self.partial).await;
    }
}

/// Removes the staged or partial file at `path`, which no upload is to find.
async fn remove(path: &Path) {
    if let Err(err) = fs::remove_file(path).await {
        let path = path.display();
        tracing::warn!(%path, err = %with_causes(&err), "removing a staged file failed");
    }
}

/// Uploads staged payloads, oldest first, for as long as their store is written to.
pub struct Uploader {
    dir: PathBuf,
    payloads: PayloadStore,
    queue: mpsc::UnboundedReceiver<String>,

    /// The payloads a previous run left staged.
    leftovers: Vec<String>,
}

impl Uploader {
    /// Uploads what a previous run left staged, then each payload as it is staged.
    pub async fn run(mut self) {
        for name in std::mem::take(&mut self.leftovers) {
            self.upload(&name).await;
        }
        while let Some(name) = self.queue.recv().await {
            self.upload(&name).await;
        }
    }

    /// Uploads the payload staged as `name`, trying again until it succeeds.
    async fn upload(&self, name: &str) {
        let mut delay = RETRY_DELAY;
        loop {
            match self.try_upload(name).await {
                Ok(()) => return,
                Err(err) => {
                    tracing::warn!(
                        name,
                        err = %with_causes(&err),
                        "uploading a staged payload failed",
                    );
                    sleep(delay).await;
                    delay = (delay * 2).min(MAX_RETRY_DELAY);
                },
            }
        }
    }

    /// Uploads the payload staged as `name`, records it as stored, gives the heights waiting for it
    /// what the store records of it, and deletes the staged copy.
    ///
    /// One no longer staged was uploaded already.
    async fn try_upload(&self, name: &str) -> anyhow::Result<()> {
        let path = self.dir.join(name);
        let commitment = name
            .split_once('.')
            .map_or(name, |(commitment, _)| commitment);
        let Ok(commitment) = commitment.parse::<VidCommitment>() else {
            tracing::warn!(name, "leaving a staged file that names no payload");
            return Ok(());
        };
        let mut file = match fs::File::open(&path).await {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };
        let records = &self.payloads.records;
        // Before the record is read, so that an expiry under way ends first, and none starts
        // during the upload.
        records
            .touch(&commitment, &PayloadRecord::default())
            .await?;
        let held = records
            .record(&commitment)
            .await?
            .is_some_and(|record| record.info.is_some());
        if !held {
            // The payload expired, or the write that staged it stopped before reporting it
            // durable.
            fs::remove_file(&path).await?;
            return Ok(());
        }
        let size = file.metadata().await?.len();
        let mut writer = self.payloads.objects.writer(&commitment, size).await?;
        let copied = async {
            loop {
                let mut chunk = BytesMut::with_capacity(CHUNK_SIZE);
                if file.read_buf(&mut chunk).await? == 0 {
                    return anyhow::Ok(());
                }
                writer.write(chunk.freeze()).await?;
            }
        };
        if let Err(err) = copied.await {
            writer.abort().await;
            return Err(err);
        }
        writer.finish().await?;
        let stored = PayloadRecord {
            stored: true,
            ..Default::default()
        };
        records.touch(&commitment, &stored).await?;
        // Before the staged copy goes, so that a failed fill is tried again.
        self.payloads.fill(&commitment).await?;
        fs::remove_file(&path).await?;
        Ok(())
    }
}

/// The payloads staged in `dir`, removing the partial writes, which were never reported durable.
async fn leftovers(dir: &Path) -> anyhow::Result<Vec<String>> {
    let mut staged = Vec::new();
    let mut entries = fs::read_dir(dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            let _ = fs::remove_file(entry.path()).await;
        } else {
            staged.push(name);
        }
    }
    Ok(staged)
}
