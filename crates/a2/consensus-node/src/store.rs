//! The consensus state a node keeps on disk, as tables of a [`consensus_store::Store`].
//!
//! This module turns typed consensus data into batch operations and back: it decides keys and
//! encodings, and the [`Writer`](crate::writer::Writer) decides when batches are applied.
//!
//! Keys that start with a view, epoch or height hold it as a big-endian `u64`, so that earlier
//! rows sort first and garbage collection is a range delete. Every value is the format byte of its
//! type, [`Stored::FORMAT`], followed by its bincode encoding; a service record is the byte
//! [`SERVICE_RECORD_FORMAT`] followed by its protobuf encoding.

use std::{
    marker::PhantomData,
    ops::Range,
    sync::{Arc, LazyLock},
};

use anyhow::{Context, bail, ensure};
use consensus_api::discovery::{ServiceRecord, SignedServiceRecord};
use consensus_store::{Batch, Bytes, KeyRange, Snapshot, Store, Table, key};
use hotshot_types::{
    data::{EpochNumber, Leaf2, VidCommitment2, ViewNumber},
    message::Proposal as SignedProposal,
    new_protocol::Proposal,
    simple_certificate::{
        Certificate1, Certificate2, LightClientStateUpdateCertificateV2, UpgradeCertificate,
    },
    simple_vote::LockView,
    traits::{node_implementation::NodeType, signature_key::SignatureKey},
    vid::avidm_gf2::AvidmGf2Common,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::sync::{mpsc, oneshot, watch};
use url::Url;

/// The first byte of a stored service record: the version of its encoding.
pub const SERVICE_RECORD_FORMAT: u8 = 1;

/// Rows of which there is at most one, under fixed keys.
static SAFETY: LazyLock<Table> = LazyLock::new(|| table("safety"));

/// View to the proposal this node voted for or made, with its leader's signature.
static PROPOSALS: LazyLock<Table> = LazyLock::new(|| table("proposals"));

/// `(view, epoch)` of each lock this node took since the last decide, to the lock's
/// `Certificate1`. A restarted node that gives up the latest locks falls back to an earlier one,
/// so every lock it may have voted vote2 on is kept.
static LOCKS: LazyLock<Table> = LazyLock::new(|| table("locks"));

/// Height to the decided leaf there, until the store acknowledges it or the log is trimmed.
static DECIDE_LOG: LazyLock<Table> = LazyLock::new(|| table("decide-log"));

/// View of an epoch root to its light client state certificate, until the view is decided.
static PENDING_STATE_CERTS: LazyLock<Table> = LazyLock::new(|| table("pending-state-certs"));

/// Epoch to the light client state certificate of its root, once decided.
static STATE_CERTS: LazyLock<Table> = LazyLock::new(|| table("state-certs"));

/// `(view, payload commitment)` of each payload a store acknowledged as durable, until garbage
/// collection passes the view. A restarted node counts these payloads as stored.
static PAYLOAD_ACKS: LazyLock<Table> = LazyLock::new(|| table("payload-acks"));

/// `(epoch, validator key)` to the newest record of the validator's API service in the epoch,
/// protobuf-encoded as it travels.
static SERVICE_RECORDS: LazyLock<Table> = LazyLock::new(|| table("service-records"));

/// The latest view this node voted, proposed or sent a timeout vote in.
const ACTED_VIEW: &[u8] = b"acted-view";

/// The view after the latest one this node voted in.
const RESTART_VIEW: &[u8] = b"restart-view";

/// This node's `Certificate1` of the last block of an epoch.
const BOUNDARY_QC: &[u8] = b"boundary-qc";

/// The decided upgrade certificate.
const UPGRADE_CERT: &[u8] = b"upgrade-cert";

/// The latest decided leaf, which a restarted node resumes from.
const ANCHOR: &[u8] = b"anchor";

/// Present once the state of the storage this store replaces has been imported.
const IMPORTED: &[u8] = b"imported";

/// Typed access to the consensus tables of a store.
pub struct ConsensusStore<T, S> {
    store: Arc<S>,
    shared: Arc<Shared>,
    _types: PhantomData<fn() -> T>,
}

impl<T, S> Clone for ConsensusStore<T, S> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
            shared: self.shared.clone(),
            _types: PhantomData,
        }
    }
}

/// What the handles of a store share.
struct Shared {
    /// Changes after each batch that adds decide log entries.
    decide_log: watch::Sender<u64>,

    /// Where writes from outside the writer go, once the writer runs.
    writer: watch::Sender<Option<mpsc::UnboundedSender<ForeignWrite>>>,
}

/// A write from outside the writer, which joins the writer's next batch.
pub(crate) struct ForeignWrite {
    pub(crate) batch: Batch,

    /// Reports the batch durable, or why it is not.
    pub(crate) done: oneshot::Sender<anyhow::Result<()>>,
}

/// One decided leaf, as the decide log holds it. Its payload is stored apart.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct Decided<T: NodeType> {
    /// The leaf, without its payload.
    pub leaf: Leaf2<T>,

    /// The certificate that certifies the leaf: the decide's own for its newest leaf, the next
    /// leaf's justify QC for an older one.
    pub cert1: Certificate1<T>,

    /// The certificate that decided the leaf, for the newest leaf of a decide.
    pub cert2: Option<Certificate2<T>>,

    /// The VID common data of the leaf's block, if this node had its share.
    pub vid_common: Option<AvidmGf2Common>,

    /// The state certificate of the epoch whose root this leaf is, if this node has it.
    pub state_cert: Option<LightClientStateUpdateCertificateV2<T>>,

    /// The parts of the state after the leaf that its header only commits to, if this node
    /// validated the leaf.
    pub state: Option<StateChange>,
}

/// The parts of the state after a block that its header only commits to, each bincode-encoded.
///
/// The decide log sends the frontier and the chain config as they are here, each tagged with its
/// type, and the reward changes as balances.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateChange {
    /// The frontier of the block Merkle tree; empty if the tree is empty.
    pub frontier: Vec<u8>,

    pub chain_config: Vec<u8>,

    /// The reward balances that differ from those of the parent block's state.
    pub reward_changes: Vec<u8>,
}

/// The latest decided leaf with the certificates that decided it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct Anchor<T: NodeType> {
    /// The leaf, without its payload.
    pub leaf: Leaf2<T>,
    pub cert1: Certificate1<T>,

    /// Absent for genesis, and for an anchor imported without one.
    pub cert2: Option<Certificate2<T>>,
}

/// What a restarted node finds in its store.
#[derive(Debug)]
pub struct Loaded<T: NodeType> {
    /// The proposals since the last garbage collection, by view.
    pub proposals: Vec<SignedProposal<T, Proposal<T>>>,

    /// The latest lock.
    pub locked_qc: Option<Certificate1<T>>,

    /// The locks before the latest one since the last decide, earliest first.
    pub earlier_locks: Vec<Certificate1<T>>,

    pub boundary_qc: Option<Certificate1<T>>,
    pub acted_view: Option<ViewNumber>,
    pub restart_view: Option<ViewNumber>,
    pub upgrade_cert: Option<UpgradeCertificate<T>>,

    /// The state certificate of the latest decided epoch root.
    pub state_cert: Option<LightClientStateUpdateCertificateV2<T>>,

    /// The latest decided leaf.
    pub anchor: Option<Anchor<T>>,

    /// The newest record of each validator's API service, per epoch.
    pub service_records: Vec<SignedServiceRecord<T>>,

    /// The payloads a store acknowledged as durable since the last garbage collection, by view.
    pub stored_payloads: Vec<(ViewNumber, VidCommitment2)>,
}

/// The state of the storage this store replaces, which the store takes over on its first open.
pub struct Import<T: NodeType> {
    pub proposals: Vec<SignedProposal<T, Proposal<T>>>,
    pub locked_qc: Option<Certificate1<T>>,
    pub boundary_qc: Option<Certificate1<T>>,
    pub acted_view: Option<ViewNumber>,
    pub restart_view: Option<ViewNumber>,
    pub upgrade_cert: Option<UpgradeCertificate<T>>,
    pub state_cert: Option<LightClientStateUpdateCertificateV2<T>>,

    /// The state certificates of epoch roots not yet decided, by the view of their root.
    pub pending_state_certs: Vec<(ViewNumber, LightClientStateUpdateCertificateV2<T>)>,

    /// The latest decided leaf.
    pub anchor: Option<Anchor<T>>,
}

impl<T: NodeType, S: Store> ConsensusStore<T, S> {
    /// Takes over `store`, an opened store of any backend, and returns it with what a restarted
    /// node resumes from.
    ///
    /// On the first open, `import` provides the state of the storage this store replaces, and
    /// the store takes it over. A failed import fails the open: a node that lost its votes and
    /// locks could vote twice in a view.
    pub async fn open(
        store: Arc<S>,
        import: impl AsyncFnOnce() -> anyhow::Result<Import<T>>,
    ) -> anyhow::Result<(Self, Loaded<T>)> {
        let store = Self::new(store);
        if !store.imported()? {
            let state = import().await.context("reading the state to import")?;
            store.import(state).context("importing state")?;
        }
        let loaded = store.load().context("loading the consensus store")?;
        Ok((store, loaded))
    }

    pub fn new(store: Arc<S>) -> Self {
        let shared = Shared {
            decide_log: watch::channel(0).0,
            writer: watch::channel(None).0,
        };
        Self {
            store,
            shared: Arc::new(shared),
            _types: PhantomData,
        }
    }

    /// Reads what a restarted node resumes from.
    pub fn load(&self) -> anyhow::Result<Loaded<T>> {
        let snap = self.store.snapshot()?;
        let proposals = values(&snap, &PROPOSALS, &KeyRange::all())
            .context("proposals")?
            .iter()
            .map(|v| decode(v.as_ref()))
            .collect::<anyhow::Result<_>>()
            .context("proposal")?;
        let state_cert = values(&snap, &STATE_CERTS, &KeyRange::all())?
            .last()
            .map(|v| decode(v.as_ref()))
            .transpose()
            .context("state certificate")?;
        let service_records = values(&snap, &SERVICE_RECORDS, &KeyRange::all())?
            .iter()
            .map(|v| Ok(SignedServiceRecord::decode(unformatted(v.as_ref())?)?))
            .collect::<anyhow::Result<_>>()
            .context("service record")?;
        let mut earlier_locks = values(&snap, &LOCKS, &KeyRange::all())?
            .iter()
            .map(|v| decode(v.as_ref()))
            .collect::<anyhow::Result<Vec<Certificate1<T>>>>()
            .context("lock")?;
        earlier_locks.sort_by_key(LockView::of);
        let locked_qc = earlier_locks.pop();
        let stored_payloads = values(&snap, &PAYLOAD_ACKS, &KeyRange::all())?
            .iter()
            .map(|v| decode(v.as_ref()))
            .collect::<anyhow::Result<_>>()
            .context("payload acknowledgement")?;
        Ok(Loaded {
            proposals,
            locked_qc,
            earlier_locks,
            boundary_qc: get(&snap, BOUNDARY_QC)?,
            acted_view: get(&snap, ACTED_VIEW)?,
            restart_view: get(&snap, RESTART_VIEW)?,
            upgrade_cert: get(&snap, UPGRADE_CERT)?,
            state_cert,
            anchor: get(&snap, ANCHOR)?,
            service_records,
            stored_payloads,
        })
    }

    /// At most `limit` decide log entries from `height` on, in height order.
    ///
    /// An entry that does not decode is left out with a warning and does not count towards
    /// `limit`. Subscribers find its height missing and take the block from elsewhere, and the
    /// entries after it are still sent.
    pub fn decided_from(&self, height: u64, limit: usize) -> anyhow::Result<Vec<Decided<T>>> {
        let snap = self.store.snapshot()?;
        let from = KeyRange::starting_at(Bytes::copy_from_slice(&key::u64(height)));
        let mut entries = Vec::new();
        for entry in snap.range(&DECIDE_LOG, &from)? {
            if entries.len() == limit {
                break;
            }
            let (k, v) = entry?;
            match decode(v.as_ref()) {
                Ok(decided) => entries.push(decided),
                Err(err) => tracing::warn!(
                    height = key::decode_u64(k.as_ref()),
                    "leaving out a decide log entry that does not decode: {err:#}"
                ),
            }
        }
        Ok(entries)
    }

    /// The earliest height the decide log holds.
    pub fn earliest_decided(&self) -> anyhow::Result<Option<u64>> {
        let snap = self.store.snapshot()?;
        let first = snap.range(&DECIDE_LOG, &KeyRange::all())?.next();
        match first {
            Some(entry) => {
                let (k, _) = entry?;
                Ok(Some(
                    key::decode_u64(k.as_ref()).context("decide log key is no height")?,
                ))
            },
            None => Ok(None),
        }
    }

    /// The protobuf-encoded records of the validators' API services for `epoch`, newest per
    /// validator.
    pub fn service_records(&self, epoch: EpochNumber) -> anyhow::Result<Vec<Bytes>> {
        let snap = self.store.snapshot()?;
        let range = KeyRange::between(
            Bytes::copy_from_slice(&key::u64(*epoch)),
            Bytes::copy_from_slice(&key::u64(*epoch + 1)),
        );
        values(&snap, &SERVICE_RECORDS, &range)?
            .into_iter()
            .map(|v| Ok(Bytes::copy_from_slice(unformatted(v.as_ref())?)))
            .collect()
    }

    /// The URLs the stored records of the API services name, each once.
    ///
    /// The records of every epoch the store keeps count, so that a validator that sends its
    /// record for a later epoch early cannot be the only service named. The records were checked
    /// against the stake table of their epoch when received.
    pub fn api_service_urls(&self) -> anyhow::Result<Vec<Url>> {
        let snap = self.store.snapshot()?;
        let mut urls = Vec::new();
        for value in values(&snap, &SERVICE_RECORDS, &KeyRange::all())? {
            let signed = SignedServiceRecord::<T>::decode(unformatted(value.as_ref())?)?;
            let url = ServiceRecord::decode(&signed.record)?.api_url;
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
        Ok(urls)
    }

    /// Changes after each batch that adds decide log entries.
    pub fn decide_log_changes(&self) -> watch::Receiver<u64> {
        self.shared.decide_log.subscribe()
    }

    /// Deletes the decide log entries of the heights in `ranges`, which a store has made
    /// durable, in the writer's next batch.
    ///
    /// Fails without a writer, before it starts or once it is gone, and when the writer stops
    /// before the batch is durable: after a failure, nothing is written any more.
    pub async fn ack(&self, ranges: &[Range<u64>]) -> anyhow::Result<()> {
        let mut batch = Batch::new();
        for range in ranges.iter().filter(|range| !range.is_empty()) {
            batch.delete_range(
                &DECIDE_LOG,
                KeyRange::between(
                    Bytes::copy_from_slice(&key::u64(range.start)),
                    Bytes::copy_from_slice(&key::u64(range.end)),
                ),
            );
        }
        let writer = self
            .shared
            .writer
            .borrow()
            .clone()
            .context("the consensus store has no writer")?;
        let (done, durable) = oneshot::channel();
        writer
            .send(ForeignWrite { batch, done })
            .map_err(|_| anyhow::anyhow!("the consensus store writer is gone"))?;
        durable
            .await
            .context("the writer stopped before the write was durable")?
    }

    /// Whether [`Self::import`] has run on this store.
    pub fn imported(&self) -> anyhow::Result<bool> {
        Ok(self.store.snapshot()?.get(&SAFETY, IMPORTED)?.is_some())
    }

    /// Writes the state of the storage this store replaces, and marks the import as done.
    ///
    /// Refuses a store that already holds an import, so that a node never mixes the state of
    /// two runs.
    pub fn import(&self, import: Import<T>) -> anyhow::Result<()> {
        if self.imported()? {
            bail!("the consensus store already holds imported state");
        }
        let mut batch = Batch::new();
        for p in &import.proposals {
            put_proposal(&mut batch, p)?;
        }
        if let Some(qc) = &import.locked_qc {
            put_lock(&mut batch, qc)?;
        }
        if let Some(qc) = &import.boundary_qc {
            put_boundary_qc(&mut batch, qc)?;
        }
        if let Some(view) = import.acted_view {
            put_acted_view(&mut batch, view)?;
        }
        if let Some(view) = import.restart_view {
            put_restart_view(&mut batch, view)?;
        }
        if let Some(cert) = &import.upgrade_cert {
            put_upgrade_cert(&mut batch, cert)?;
        }
        if let Some(cert) = &import.state_cert {
            batch.put(&STATE_CERTS, key::u64(*cert.epoch).to_vec(), encode(cert)?);
        }
        for (view, cert) in &import.pending_state_certs {
            put_pending_state_cert(&mut batch, *view, cert)?;
        }
        if let Some(anchor) = &import.anchor {
            put_anchor(&mut batch, anchor)?;
        }
        batch.put(&SAFETY, IMPORTED, encode(&())?);
        self.store.apply(&batch)?;
        Ok(())
    }

    pub(crate) fn store(&self) -> &Arc<S> {
        &self.store
    }

    /// Makes `writer` the one through which writes from elsewhere go.
    pub(crate) fn attach_writer(&self, writer: mpsc::UnboundedSender<ForeignWrite>) {
        self.shared.writer.send_replace(Some(writer));
    }

    /// Reports that a batch added decide log entries.
    pub(crate) fn decide_log_written(&self) {
        self.shared.decide_log.send_modify(|n| *n += 1);
    }
}

/// Stores `view` as the latest view this node acted in.
pub(crate) fn put_acted_view(batch: &mut Batch, view: ViewNumber) -> anyhow::Result<()> {
    batch.put(&SAFETY, ACTED_VIEW, encode(&view)?);
    Ok(())
}

/// Stores `view` as the view a restarted node resumes in.
pub(crate) fn put_restart_view(batch: &mut Batch, view: ViewNumber) -> anyhow::Result<()> {
    batch.put(&SAFETY, RESTART_VIEW, encode(&view)?);
    Ok(())
}

pub(crate) fn put_proposal<T: NodeType>(
    batch: &mut Batch,
    proposal: &SignedProposal<T, Proposal<T>>,
) -> anyhow::Result<()> {
    batch.put(
        &PROPOSALS,
        key::u64(*proposal.data.view_number).to_vec(),
        encode(proposal)?,
    );
    Ok(())
}

pub(crate) fn put_pending_state_cert<T: NodeType>(
    batch: &mut Batch,
    view: ViewNumber,
    cert: &LightClientStateUpdateCertificateV2<T>,
) -> anyhow::Result<()> {
    batch.put(
        &PENDING_STATE_CERTS,
        key::u64(*view).to_vec(),
        encode(cert)?,
    );
    Ok(())
}

/// Adds `qc` to the locks.
pub(crate) fn put_lock<T: NodeType>(batch: &mut Batch, qc: &Certificate1<T>) -> anyhow::Result<()> {
    let lock = LockView::of(qc);
    batch.put(
        &LOCKS,
        key::u64_pair(*lock.view, *lock.epoch).to_vec(),
        encode(qc)?,
    );
    Ok(())
}

/// Stores `qc` as the boundary certificate. The writer checks that it is later than the stored
/// one.
pub(crate) fn put_boundary_qc<T: NodeType>(
    batch: &mut Batch,
    qc: &Certificate1<T>,
) -> anyhow::Result<()> {
    batch.put(&SAFETY, BOUNDARY_QC, encode(qc)?);
    Ok(())
}

pub(crate) fn put_upgrade_cert<T: NodeType>(
    batch: &mut Batch,
    cert: &UpgradeCertificate<T>,
) -> anyhow::Result<()> {
    batch.put(&SAFETY, UPGRADE_CERT, encode(cert)?);
    Ok(())
}

/// Stores `anchor` as the latest decided leaf.
pub(crate) fn put_anchor<T: NodeType>(batch: &mut Batch, anchor: &Anchor<T>) -> anyhow::Result<()> {
    batch.put(&SAFETY, ANCHOR, encode(anchor)?);
    Ok(())
}

/// Appends `entry` to the decide log, at its leaf's height.
pub(crate) fn put_decided<T: NodeType>(
    batch: &mut Batch,
    entry: &Decided<T>,
) -> anyhow::Result<()> {
    batch.put(
        &DECIDE_LOG,
        key::u64(entry.leaf.height()).to_vec(),
        encode(entry)?,
    );
    Ok(())
}

/// Deletes the decide log entries of the heights before `height`.
pub(crate) fn drop_decided_before(batch: &mut Batch, height: u64) {
    batch.delete_range(
        &DECIDE_LOG,
        KeyRange::before(Bytes::copy_from_slice(&key::u64(height))),
    );
}

/// Stores `cert`, of the epoch root decided in `view`, as the certificate of its epoch.
pub(crate) fn decide_state_cert<T: NodeType>(
    batch: &mut Batch,
    view: ViewNumber,
    cert: &LightClientStateUpdateCertificateV2<T>,
) -> anyhow::Result<()> {
    batch.put(&STATE_CERTS, key::u64(*cert.epoch).to_vec(), encode(cert)?);
    batch.delete(&PENDING_STATE_CERTS, key::u64(*view).to_vec());
    Ok(())
}

/// Deletes the certificates of the epochs before `epoch`, since a restart resumes with the latest
/// only.
pub(crate) fn forget_state_certs_before(batch: &mut Batch, epoch: EpochNumber) {
    batch.delete_range(
        &STATE_CERTS,
        KeyRange::before(Bytes::copy_from_slice(&key::u64(*epoch))),
    );
}

/// The state certificate of the epoch root proposed in `view`, as `snap` holds it pending.
pub(crate) fn pending_state_cert<T: NodeType>(
    snap: &impl Snapshot,
    view: ViewNumber,
) -> anyhow::Result<Option<LightClientStateUpdateCertificateV2<T>>> {
    snap.get(&PENDING_STATE_CERTS, &key::u64(*view))?
        .map(|v| decode(v.as_ref()))
        .transpose()
}

/// Records that a store acknowledged the payload with `commitment` of the block proposed in
/// `view` as durable.
pub(crate) fn put_payload_ack(
    batch: &mut Batch,
    view: ViewNumber,
    commitment: &VidCommitment2,
) -> anyhow::Result<()> {
    let mut k = key::u64(*view).to_vec();
    k.extend(bincode::serialize(commitment)?);
    batch.put(&PAYLOAD_ACKS, k, encode(&(view, *commitment))?);
    Ok(())
}

/// Deletes the proposals, locks, payload acknowledgements and undecided state certificates of
/// views before `view`, which is no later than the anchor's, but keeps the locks of the view of
/// `latest_lock`.
///
/// A state certificate still pending there belongs to an epoch root that was not decided, or
/// that was decided before the certificate arrived.
pub(crate) fn collect_garbage(batch: &mut Batch, view: ViewNumber, latest_lock: Option<LockView>) {
    let before = |view: ViewNumber| KeyRange::before(Bytes::copy_from_slice(&key::u64(*view)));
    batch.delete_range(&PROPOSALS, before(view));
    batch.delete_range(&PENDING_STATE_CERTS, before(view));
    batch.delete_range(&PAYLOAD_ACKS, before(view));
    let locks_before = latest_lock.map_or(view, |lock| view.min(lock.view));
    batch.delete_range(&LOCKS, before(locks_before));
}

/// Replaces the stored record of the record's signer in its epoch.
pub(crate) fn put_service_record<T: NodeType>(
    batch: &mut Batch,
    record: &SignedServiceRecord<T>,
) -> anyhow::Result<()> {
    let epoch = ServiceRecord::decode(&record.record)?.epoch;
    let mut k = key::u64(*epoch).to_vec();
    k.extend(record.signer.to_bytes());
    batch.put(&SERVICE_RECORDS, k, formatted(&record.encode()));
    Ok(())
}

/// Deletes the records of the epochs before `epoch`.
pub(crate) fn drop_service_records(batch: &mut Batch, epoch: EpochNumber) {
    batch.delete_range(
        &SERVICE_RECORDS,
        KeyRange::before(Bytes::copy_from_slice(&key::u64(*epoch))),
    );
}

/// The values of the entries of `table` whose keys lie in `keys`, in key order.
fn values<S: Snapshot>(snap: &S, table: &Table, keys: &KeyRange) -> anyhow::Result<Vec<Bytes>> {
    snap.range(table, keys)?
        .map(|entry| Ok(Bytes::copy_from_slice(entry?.1.as_ref())))
        .collect()
}

/// The value of the fixed row `name`.
fn get<V: Stored>(snap: &impl Snapshot, name: &[u8]) -> anyhow::Result<Option<V>> {
    snap.get(&SAFETY, name)?
        .map(|v| decode(v.as_ref()))
        .transpose()
        .with_context(|| String::from_utf8_lossy(name).into_owned())
}

/// `value` as stored: [`Stored::FORMAT`], then its bincode encoding.
fn encode<V: Stored>(value: &V) -> anyhow::Result<Bytes> {
    let mut bytes = vec![V::FORMAT];
    bincode::serialize_into(&mut bytes, value)?;
    Ok(bytes.into())
}

/// The value `bytes` encodes, of the format its first byte names.
fn decode<V: Stored>(bytes: &[u8]) -> anyhow::Result<V> {
    match bytes.split_first() {
        Some((&format, encoded)) if format == V::FORMAT => Ok(bincode::deserialize(encoded)?),
        Some((&format, encoded)) => V::decode_format(format, encoded),
        None => bail!("an empty value"),
    }
}

/// `encoded` behind [`SERVICE_RECORD_FORMAT`].
fn formatted(encoded: &[u8]) -> Bytes {
    [&[SERVICE_RECORD_FORMAT], encoded].concat().into()
}

/// The encoding behind the format byte of a stored service record.
fn unformatted(bytes: &[u8]) -> anyhow::Result<&[u8]> {
    let (&format, encoded) = bytes.split_first().context("empty value")?;
    ensure!(
        format == SERVICE_RECORD_FORMAT,
        "a service record of format {format}, this node reads {SERVICE_RECORD_FORMAT}"
    );
    Ok(encoded)
}

/// A value the store keeps, bincode-encoded behind the format byte of its type.
trait Stored: Serialize + DeserializeOwned {
    /// The format this version writes, the first byte of the type's values.
    ///
    /// It changes only for a change that readers of the current format cannot read. A release
    /// that adds a format reads it in [`Stored::decode_format`] and keeps writing the current one;
    /// a later release writes the new one. So a node rolled back by one release reads every row,
    /// and a type's change leaves the values of the other types as they are.
    const FORMAT: u8 = 1;

    /// The value of `format`, a format other than [`Stored::FORMAT`], that `encoded` holds.
    fn decode_format(format: u8, _encoded: &[u8]) -> anyhow::Result<Self> {
        bail!(
            "a value of format {format}, this node reads {}",
            Self::FORMAT
        )
    }
}

impl Stored for () {}

impl Stored for ViewNumber {}

impl Stored for (ViewNumber, VidCommitment2) {}

impl<T: NodeType> Stored for SignedProposal<T, Proposal<T>> {}

impl<T: NodeType> Stored for Certificate1<T> {}

impl<T: NodeType> Stored for UpgradeCertificate<T> {}

impl<T: NodeType> Stored for LightClientStateUpdateCertificateV2<T> {}

impl<T: NodeType> Stored for Anchor<T> {}

impl<T: NodeType> Stored for Decided<T> {}

fn table(name: &str) -> Table {
    Table::new(name).expect("valid table name")
}

#[cfg(test)]
pub(crate) mod tests;
