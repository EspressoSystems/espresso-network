//! Payloads made durable on local disk before they are in the object store.
//!
//! A consensus node votes on a block only once a store service reports its payload durable, so
//! the store service stages it locally, reports it, and uploads it after. An [`Uploader`] copies
//! staged payloads to the object store, several at once, records them as stored, and deletes the
//! staged copies. A restarted uploader uploads what is still staged.

use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use anyhow::Context;
use bytes::{Bytes, BytesMut};
use futures::{StreamExt, stream};
use hotshot_metrics::{Histogram, Metrics};
use hotshot_types::data::VidCommitment;
use store_api::wire::CHUNK_SIZE;
use tokio::{
    fs,
    io::AsyncReadExt,
    sync::{mpsc, watch},
    time::{Instant, sleep},
};

use super::{PayloadStore, records::PayloadRecord};
use crate::with_causes;

/// How many bytes a staged writer writes before it starts writing them to disk.
///
/// The writes go to the page cache; starting their writeback as the payload comes leaves less for
/// the sync that makes it durable.
const WRITEBACK_BYTES: u64 = 8 << 20;

/// How long the uploader waits after a failed upload at first.
const RETRY_DELAY: Duration = Duration::from_millis(100);

/// How long the uploader waits after a failed upload at most.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

/// How many staged payloads upload at once.
///
/// Each reserves the object store's turns for its parts before its first part goes up, in about the
/// order they were staged, so more uploads do not take more bandwidth or slow one under way: they
/// run side by side only while their parts fit, and use the turns of an upload that completes or
/// records its payload.
const PARALLEL_UPLOADS: usize = 4;

/// Payloads this process made durable in a local directory and has not uploaded yet.
///
/// Each write stages a file of its own, `{commitment}.{write}`, which only its own upload deletes,
/// since one payload can be staged twice at once.
#[derive(Clone, Debug)]
pub(crate) struct Staging {
    dir: PathBuf,
    uploads: mpsc::UnboundedSender<Queued>,

    /// How many bytes the staged files hold.
    staged: Arc<watch::Sender<u64>>,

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
        let (leftovers, size) = leftovers(&dir)
            .await
            .with_context(|| format!("reading the staged payloads in {}", dir.display()))?;
        let staged = Arc::new(watch::Sender::new(size));
        let (uploads, queue) = mpsc::unbounded_channel();
        let opened = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos() as u64);
        let staging = Self {
            dir: dir.clone(),
            uploads,
            staged: staged.clone(),
            writes: Arc::new(AtomicU64::new(opened)),
        };
        let uploader = Uploader {
            queue,
            leftovers,
            copier: Copier {
                dir,
                payloads,
                staged,
            },
        };
        Ok((staging, uploader))
    }

    /// How many bytes are staged, as it changes.
    pub(crate) fn staged_bytes(&self) -> StagedBytes {
        StagedBytes(self.staged.subscribe())
    }

    /// A writer of the payload `commitment` to the staging directory, for its bytes in order.
    pub(crate) async fn writer(&self, commitment: &VidCommitment) -> anyhow::Result<StagedWriter> {
        let write = self.writes.fetch_add(1, Ordering::Relaxed);
        let name = format!("{commitment}.{write}");
        let partial = self.dir.join(format!(".{name}"));
        let file = Arc::new(fs::File::create(&partial).await?.into_std().await);
        Ok(StagedWriter {
            dir: self.dir.clone(),
            name,
            partial,
            file,
            written: 0,
            written_back: 0,
            staged: self.staged.clone(),
        })
    }

    /// Removes the staged file `name`, which is not to be uploaded.
    pub(crate) async fn discard(&self, name: &str) {
        unstage(&self.staged, &self.dir.join(name)).await;
    }

    /// Queues the staged file `name` for upload.
    ///
    /// The payload's record says it is held before this, so that the uploader finds the record.
    pub(crate) fn queue(&self, name: String) {
        let _ = self.uploads.send(Queued {
            name,
            since: Instant::now(),
        });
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
    file: Arc<std::fs::File>,

    /// How many bytes it wrote.
    written: u64,

    /// How many of the bytes written it started writing to disk.
    written_back: u64,

    /// The bytes staged, which the payload adds to once staged.
    staged: Arc<watch::Sender<u64>>,
}

impl StagedWriter {
    /// Writes the next `bytes` of the payload.
    ///
    /// It writes them in pieces, each in a blocking job of its own, as a file of the runtime would.
    /// Once a piece brings the bytes not yet written back to [`WRITEBACK_BYTES`], the same job
    /// starts their writeback to disk, so that it overlaps the writes that follow, also when the
    /// whole payload comes at once.
    pub(crate) async fn write(&mut self, mut bytes: Bytes) -> anyhow::Result<()> {
        while !bytes.is_empty() {
            let piece = bytes.split_to(bytes.len().min(WRITEBACK_BYTES as usize));
            let from = self.written_back;
            self.written += piece.len() as u64;
            let back = (self.written - from >= WRITEBACK_BYTES).then_some(self.written - from);
            let file = self.file.clone();
            let written = tokio::task::spawn_blocking(move || {
                (&*file).write_all(&piece)?;
                if let Some(len) = back {
                    write_back(&file, from, len);
                }
                std::io::Result::Ok(())
            });
            written.await??;
            if back.is_some() {
                self.written_back = self.written;
            }
        }
        Ok(())
    }

    /// Stages the written payload durably.
    ///
    /// Returns the name of the staged file, for [`Staging::queue`].
    ///
    /// A writer that fails removes what it wrote.
    pub(crate) async fn finish(self) -> anyhow::Result<String> {
        let file = self.file.clone();
        if let Err(err) = tokio::task::spawn_blocking(move || file.sync_all()).await? {
            remove(&self.partial).await;
            return Err(err.into());
        }
        let staged = self.dir.join(&self.name);
        fs::rename(&self.partial, &staged).await?;
        self.staged.send_modify(|staged| *staged += self.written);
        let synced = async { fs::File::open(&self.dir).await?.sync_all().await };
        if let Err(err) = synced.await {
            if remove(&staged).await {
                self.staged
                    .send_modify(|staged| *staged = staged.saturating_sub(self.written));
            }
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

/// Starts writing the `len` bytes of `file` from `from` to disk, without waiting for them.
///
/// It is a hint: a write that fails is reported by the sync that makes the file durable.
fn write_back(file: &std::fs::File, from: u64, len: u64) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;

        // SAFETY: the descriptor belongs to `file`, which is open during the call.
        unsafe {
            libc::sync_file_range(
                file.as_raw_fd(),
                from as libc::off64_t,
                len as libc::off64_t,
                libc::SYNC_FILE_RANGE_WRITE,
            )
        };
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (file, from, len);
}

/// How many bytes are staged, as it changes.
#[derive(Clone, Debug)]
pub struct StagedBytes(watch::Receiver<u64>);

impl StagedBytes {
    /// The bytes staged now.
    pub fn now(&self) -> u64 {
        *self.0.borrow()
    }

    /// The bytes staged as `staged` gives them.
    #[cfg(test)]
    pub(crate) fn from_receiver(staged: watch::Receiver<u64>) -> Self {
        Self(staged)
    }

    /// Waits until fewer than `limit` bytes are staged.
    ///
    /// Returns at once if the staging area is gone, as its uploader then stopped, which stops the
    /// service.
    pub async fn below(&mut self, limit: u64) {
        let _ = self.0.wait_for(|staged| *staged < limit).await;
    }
}

/// Removes the staged file at `path`, taking its size off `staged`.
async fn unstage(staged: &watch::Sender<u64>, path: &Path) {
    let size = fs::metadata(path)
        .await
        .map_or(0, |metadata| metadata.len());
    if remove(path).await {
        staged.send_modify(|staged| *staged = staged.saturating_sub(size));
    }
}

/// Removes the staged or partial file at `path`, which no upload is to find; whether it did.
async fn remove(path: &Path) -> bool {
    match fs::remove_file(path).await {
        Ok(()) => true,
        Err(err) => {
            let path = path.display();
            tracing::warn!(%path, err = %with_causes(&err), "removing a staged file failed");
            false
        },
    }
}

/// Uploads staged payloads, oldest first and [`PARALLEL_UPLOADS`] at once, for as long as their
/// store is written to.
pub struct Uploader {
    queue: mpsc::UnboundedReceiver<Queued>,

    /// The payloads a previous run left staged.
    leftovers: Vec<String>,

    copier: Copier,
}

impl Uploader {
    /// Uploads what a previous run left staged, then each payload as it is staged, recording how
    /// long they take in `metrics`.
    ///
    /// The staging time of what a previous run left is not known, so it is not recorded.
    pub async fn run(self, metrics: UploadMetrics) {
        let Self {
            queue,
            leftovers,
            copier,
        } = self;
        let leftovers = stream::iter(leftovers).map(|name| (name, None));
        let queued = stream::unfold(queue, async |mut queue| {
            let queued = queue.recv().await?;
            Some(((queued.name, Some(queued.since)), queue))
        });
        let (copier, metrics) = (&copier, &metrics);
        leftovers
            .chain(queued)
            .for_each_concurrent(PARALLEL_UPLOADS, |(name, since)| async move {
                copier.upload(&name, since, metrics).await
            })
            .await;
    }
}

/// How the uploads of a store service go.
pub struct UploadMetrics {
    /// Seconds from staging a payload until it is stored.
    ///
    /// Readers of a height whose payload is staged wait for the rest of this, as the height is
    /// complete only once its payload is stored.
    staged: Box<dyn Histogram>,

    /// Seconds an upload that succeeds takes, from having its turns until the payload is in the
    /// object store.
    upload: Box<dyn Histogram>,
}

impl UploadMetrics {
    /// The histograms in `metrics`.
    pub fn new(metrics: &dyn Metrics) -> Self {
        Self {
            staged: metrics.create_histogram("payload_staged_seconds".into(), Some("s".into())),
            upload: metrics.create_histogram("payload_upload_seconds".into(), Some("s".into())),
        }
    }
}

/// A payload staged for upload.
#[derive(Debug)]
struct Queued {
    /// The name of its staged file.
    name: String,

    /// When it was staged.
    since: Instant,
}

/// Copies staged payloads to the object store.
struct Copier {
    dir: PathBuf,
    payloads: PayloadStore,

    /// The bytes staged, which each upload takes its payload off.
    staged: Arc<watch::Sender<u64>>,
}

impl Copier {
    /// Uploads the payload staged as `name` at `since`, if known, trying again until it succeeds.
    async fn upload(&self, name: &str, since: Option<Instant>, metrics: &UploadMetrics) {
        let mut delay = RETRY_DELAY;
        loop {
            match self.try_upload(name).await {
                Ok(uploaded) => {
                    if let Some(took) = uploaded {
                        metrics.upload.add_point(took.as_secs_f64());
                        if let Some(since) = since {
                            metrics.staged.add_point(since.elapsed().as_secs_f64());
                        }
                    }
                    return;
                },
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
    /// what the store records of it, and deletes the staged copy; how long the upload took once it
    /// had its turns, if it uploaded it.
    ///
    /// One no longer staged was uploaded already.
    async fn try_upload(&self, name: &str) -> anyhow::Result<Option<Duration>> {
        let path = self.dir.join(name);
        let Some(commitment) = staged_payload(name) else {
            tracing::warn!(name, "leaving a staged file that names no payload");
            return Ok(None);
        };
        let mut file = match fs::File::open(&path).await {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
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
        let size = file.metadata().await?.len();
        if !held {
            // The payload expired, or the write that staged it stopped before reporting it
            // durable.
            fs::remove_file(&path).await?;
            self.unstaged(size);
            return Ok(None);
        }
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
        let took = writer.finish().await?;
        let stored = PayloadRecord {
            stored: true,
            ..Default::default()
        };
        records.touch(&commitment, &stored).await?;
        // Before the staged copy goes, so that a failed fill is tried again.
        self.payloads.fill(&commitment).await?;
        fs::remove_file(&path).await?;
        self.unstaged(size);
        Ok(Some(took))
    }

    /// Takes a staged file of `size` bytes, which is removed, off the bytes staged.
    fn unstaged(&self, size: u64) {
        self.staged
            .send_modify(|staged| *staged = staged.saturating_sub(size));
    }
}

/// The payloads staged in `dir` and how many bytes they hold, removing the partial writes, which
/// were never reported durable.
async fn leftovers(dir: &Path) -> anyhow::Result<(Vec<String>, u64)> {
    let mut staged = Vec::new();
    let mut size = 0;
    let mut entries = fs::read_dir(dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            let _ = fs::remove_file(entry.path()).await;
        } else {
            // Only staged payloads count, not what else the directory holds, such as a volume's
            // `lost+found`, which the uploader leaves alone.
            let metadata = entry.metadata().await?;
            if metadata.is_file() && staged_payload(&name).is_some() {
                size += metadata.len();
            }
            staged.push(name);
        }
    }
    Ok((staged, size))
}

/// The payload the staged file `name` holds, if it names one.
fn staged_payload(name: &str) -> Option<VidCommitment> {
    let commitment = name
        .split_once('.')
        .map_or(name, |(commitment, _)| commitment);
    commitment.parse().ok()
}
