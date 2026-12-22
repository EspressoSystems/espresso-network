//! The chain as the store keeps it.

use std::{fmt, ops::Range, time::SystemTime};

use bytes::Bytes;
use committable::Commitment;
use espresso_types::{
    BlockMerkleTree, ChainConfig, Header, Leaf2, NamespaceId, SeqTypes, Transaction,
    v0_3::RewardAmount, v0_4::RewardAccountV2,
};
use futures::stream::BoxStream;
use hotshot_types::{
    data::{BlockNumber, VidCommitment, VidCommon},
    simple_certificate::{Certificate1, Certificate2, LightClientStateUpdateCertificateV2},
};
use jf_merkle_tree_compat::MerkleTreeScheme;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::encoding::decode;

/// The store's record of one block height.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    /// The proposal of the block, without its payload.
    ///
    /// It holds the block's header, view, epoch, parent certificate and timeout evidence.
    pub proposal: Leaf2,

    /// The certificate that certifies the block.
    ///
    /// It is the decide's own if the block was the newest of a decide, otherwise the parent
    /// certificate of the block after it.
    pub cert1: Certificate1<SeqTypes>,
}

impl Item {
    /// The height of the block.
    pub fn height(&self) -> BlockNumber {
        BlockNumber::new(self.proposal.height())
    }
}

/// What the store keeps of a height apart from its item.
///
/// Each is absent until it is known.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parts {
    /// What readers need to know of the payload without reading it.
    pub payload_info: Option<PayloadInfo>,

    /// The transactions and totals of the payload.
    ///
    /// The store keeps it in the form the transaction lookup and the totals need, and never reads
    /// it back: a read leaves it `None`.
    pub payload_index: Option<PayloadIndex>,

    pub vid_common: Option<VidCommon>,

    /// The certificate that decided the block directly, if one did.
    pub cert2: Option<Certificate2<SeqTypes>>,

    /// The light client state certificate of the epoch the block is the root of.
    pub state_cert: Option<LightClientStateUpdateCertificateV2<SeqTypes>>,

    /// Whether `cert2` and `state_cert` are as complete as consensus made them.
    ///
    /// True for a height from the decide log. A height without it may lack certificates it has,
    /// since a peer's lack of a certificate is never taken as proof that there is none.
    pub certs_known: bool,

    /// The state after the block, as consensus sent it with the block.
    pub state: Option<BlockState>,
}

/// The state after a block as far as its header does not commit to it.
///
/// Consensus sends it with each block it validated. The reward balances are those the block
/// changed, so the state after a block follows from the state before it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockState {
    /// The frontier of the block Merkle tree, unless the tree is empty.
    pub frontier: Option<BlocksFrontier>,

    pub chain_config: ChainConfig,

    /// The reward balances that differ from those of the state before the block.
    pub reward_changes: Vec<(RewardAccountV2, RewardAmount)>,
}

/// The frontier of the block Merkle tree: the path to its newest leaf.
pub type BlocksFrontier = <BlockMerkleTree as MerkleTreeScheme>::MembershipProof;

/// What the store holds of a payload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PayloadStatus {
    /// The store holds the payload durably, in its object store or still on its way there.
    pub held: bool,

    /// The payload is in the object store, so the store serves it.
    pub stored: bool,
}

/// Where a reader gets a payload from.
pub enum PayloadSource {
    /// The URL of the whole payload in the object store, which the reader can reach.
    ///
    /// A reader that asked for a range of bytes takes the range from there. The URL may be valid
    /// only for a short while, such as a signed one: a reader uses it at once, neither keeps it
    /// nor hands it on for later, and asks the store again if fetching from it fails.
    Url(Url),

    /// The bytes asked for, in chunks.
    Chunks(BoxStream<'static, anyhow::Result<Bytes>>),
}

impl fmt::Debug for PayloadSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Url(url) => f.debug_tuple("Url").field(url).finish(),
            Self::Chunks(_) => f.debug_tuple("Chunks").finish_non_exhaustive(),
        }
    }
}

/// What readers need to know of a payload without reading it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayloadInfo {
    /// The BLAKE3 hash of the payload's bytes.
    pub blake3: [u8; 32],

    pub size: u64,

    /// How many transactions the payload holds, counted by its block's header.
    pub num_transactions: u64,
}

/// A height as the store encodes it: the item, and the parts it has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub height: BlockNumber,
    pub item: Bytes,
    pub parts: Vec<(Part, Bytes)>,
}

impl Record {
    /// The decoded item.
    pub fn item(&self) -> anyhow::Result<Item> {
        decode(&self.item)
    }

    /// The decoded parts.
    ///
    /// A record leaves out the payload index and the state, so [`Parts::payload_index`] and
    /// [`Parts::state`] are `None`.
    pub fn parts(&self) -> anyhow::Result<Parts> {
        let mut decoded = Parts::default();
        for (part, bytes) in &self.parts {
            match part {
                Part::VidCommon => decoded.vid_common = Some(decode(bytes)?),
                Part::Cert2 => decoded.cert2 = Some(decode(bytes)?),
                Part::StateCert => decoded.state_cert = Some(decode(bytes)?),
                Part::CertsKnown => decoded.certs_known = true,
                Part::PayloadInfo => decoded.payload_info = Some(decode(bytes)?),
                // Left out of a record; see `Part`.
                Part::Index | Part::PayloadStored | Part::State => {},
            }
        }
        Ok(decoded)
    }
}

/// What the store finds a height by: a commitment, a time, or a certificate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup {
    /// The block's hash, which its certificates sign.
    BlockHash(Commitment<Leaf2>),

    /// The commitment of the block's header.
    Header(Commitment<Header>),

    /// A payload commitment, which blocks with the same payload share.
    ///
    /// A lookup by it finds the earliest of them.
    Payload(VidCommitment),

    /// The newest stored block from before this time.
    Before(SystemTime),

    /// The earliest stored block from this height on that the store holds a `Certificate2` of,
    /// which decided it directly.
    Cert2From(BlockNumber),
}

/// A part of a height that is stored apart from its item, and can arrive after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Part {
    VidCommon,
    Cert2,
    StateCert,

    /// An empty marker that the height's certificates are complete.
    ///
    /// The height's `Certificate2` and state certificate are as complete as consensus made them, so
    /// a height without them has none.
    CertsKnown,

    /// The height's [`PayloadInfo`].
    PayloadInfo,

    /// The height's [`PayloadIndex`].
    ///
    /// The store keeps it in the form the transaction lookup and the totals need. As a part it is
    /// an empty marker that says the height has it, and a record leaves it out.
    Index,

    /// An empty marker that the height's payload is in the store's object store.
    ///
    /// The store sets it itself, once the payload is there, so a search for heights missing it
    /// finds the payloads to fetch. A record leaves it out: the receiving store has to be given
    /// the payload.
    PayloadStored,

    /// The height's [`BlockState`].
    ///
    /// A record leaves it out, since nothing a receiver holds can check it.
    State,
}

impl Part {
    /// Every part, in [`Part`] order.
    pub const ALL: [Part; 8] = [
        Self::VidCommon,
        Self::Cert2,
        Self::StateCert,
        Self::CertsKnown,
        Self::PayloadInfo,
        Self::Index,
        Self::PayloadStored,
        Self::State,
    ];
}

/// How many transactions, and how many payload bytes, some heights hold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Totals {
    pub transactions: u64,
    pub bytes: u64,
}

impl std::ops::AddAssign for Totals {
    fn add_assign(&mut self, other: Self) {
        self.transactions += other.transactions;
        self.bytes += other.bytes;
    }
}

/// How many transactions and bytes each namespace of one height holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeightTotals {
    /// Each namespace with transactions, in no particular order; empty if the payload was
    /// refused.
    pub namespaces: Vec<(NamespaceId, Totals)>,

    /// Whether the store refused to index the payload, so that nothing of it is counted.
    pub refused: bool,
}

/// A table of the store's database, with how much it holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableSize {
    /// The table's name, in Postgres with its schema.
    pub name: String,

    /// How many rows it has. Postgres estimates it from its statistics; SQLite counts them.
    pub rows: u64,

    /// Its size on disk with its indexes, if the database tells it. SQLite does not.
    pub bytes: Option<u64>,
}

/// Where a stored transaction is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransactionPlace {
    pub hash: Commitment<Transaction>,

    pub height: BlockNumber,

    /// The transaction's index in block order, starting at 0.
    pub position: u64,

    /// Where its bytes are.
    pub location: TransactionLocation,
}

/// A transaction's rank among all stored transactions: by height, then namespace, then index in
/// the namespace.
///
/// This is the order in which main's explorer lists transactions, newest first. It differs from
/// block order where a block's namespaces are not in the order of their ids.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TransactionRank {
    pub height: BlockNumber,
    pub namespace: NamespaceId,
    pub index_in_namespace: u64,
}

impl TransactionRank {
    /// The rank of the transaction at `place`.
    pub fn of(place: &TransactionPlace) -> Self {
        Self {
            height: place.height,
            namespace: place.location.namespace,
            index_in_namespace: place.location.index_in_namespace,
        }
    }
}

/// Where a transaction's bytes are in its payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransactionLocation {
    pub namespace: NamespaceId,

    /// The transaction's index in its namespace, starting at 0.
    pub index_in_namespace: u64,

    /// The transaction's bytes in the payload.
    pub range: Range<u64>,
}

/// How many transactions, and how many payload bytes, a range of heights holds, and how many of
/// its heights have a payload the store refused to index, whose transactions and bytes it does not
/// count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RangeTotals {
    pub totals: Totals,
    pub refused: u64,
}

/// The first height the store keeps and the newest height it has an item of.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bounds {
    /// Everything before it is pruned.
    pub floor: BlockNumber,

    pub newest: Option<BlockNumber>,
}

/// What [`Store::missing`](crate::Store::missing) looks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Missing {
    /// Heights without an item, before the newest height with one.
    Item,

    /// Heights with an item but without this part.
    Part(Part),
}

/// The order in which ranges of heights come.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    OldestFirst,
    NewestFirst,
}

/// What the transaction lookup and the totals take from a payload.
///
/// It holds the hash of each transaction, in block order, and how many transactions and bytes each
/// namespace and the whole payload hold. The index of a payload the store refused to index holds
/// nothing but why: its height counts as indexed, and the totals count it apart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayloadIndex {
    /// Each transaction's hash, at its position in the block.
    #[serde(with = "raw_commitments")]
    pub transactions: Vec<Commitment<Transaction>>,

    /// Each namespace with transactions, by id.
    pub namespaces: Vec<(NamespaceId, Totals)>,

    /// The whole payload.
    pub total: Totals,

    /// Why the store did not index the payload, if it did not.
    pub refused: Option<IndexRefusal>,

    /// Where each transaction's bytes are in the payload, in the order of `transactions`.
    pub ranges: Vec<Range<u64>>,
}

impl PayloadIndex {
    /// Where the transaction at `position` is, or `None` if the index has fewer transactions.
    pub fn location(&self, position: u64) -> Option<TransactionLocation> {
        let range = self.ranges.get(usize::try_from(position).ok()?)?.clone();
        let mut first = 0;
        for (namespace, totals) in &self.namespaces {
            if position < first + totals.transactions {
                return Some(TransactionLocation {
                    namespace: *namespace,
                    index_in_namespace: position - first,
                    range,
                });
            }
            first += totals.transactions;
        }
        None
    }

    /// Where each transaction is, in block order.
    ///
    /// Fails unless the index has a range for each transaction, and its namespaces count them all.
    pub fn locations(&self) -> anyhow::Result<Vec<TransactionLocation>> {
        let counted: u64 = self
            .namespaces
            .iter()
            .map(|(_, totals)| totals.transactions)
            .sum();
        let transactions = self.transactions.len() as u64;
        anyhow::ensure!(
            self.ranges.len() as u64 == transactions && counted == transactions,
            "an index of {transactions} transactions with {} ranges, its namespaces counting \
             {counted}",
            self.ranges.len(),
        );
        let mut ranges = self.ranges.iter().cloned();
        let mut locations = Vec::with_capacity(self.ranges.len());
        for (namespace, totals) in &self.namespaces {
            for index_in_namespace in 0..totals.transactions {
                locations.push(TransactionLocation {
                    namespace: *namespace,
                    index_in_namespace,
                    range: ranges.next().expect("counted"),
                });
            }
        }
        Ok(locations)
    }
}

/// Why the store did not index a payload.
///
/// Neither happens to a payload an honest leader built, since consensus checks the namespace table
/// and not the transaction tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndexRefusal {
    /// The namespace table is invalid for the payload.
    NamespaceTable,

    /// The transactions together span more bytes than the payload has, which only transactions
    /// that overlap do.
    OverlappingTransactions,
}

/// Serializes commitments as their 32 bytes each, rather than as the tagged base64 of the serde
/// impl of [`Commitment`].
mod raw_commitments {
    use committable::{Commitment, Committable};
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<T, S>(commitments: &[Commitment<T>], s: S) -> Result<S::Ok, S::Error>
    where
        T: Committable,
        S: Serializer,
    {
        s.collect_seq(
            commitments
                .iter()
                .map(|commitment| <[u8; 32]>::from(*commitment)),
        )
    }

    pub(super) fn deserialize<'de, T, D>(d: D) -> Result<Vec<Commitment<T>>, D::Error>
    where
        T: Committable,
        D: Deserializer<'de>,
    {
        let raw = Vec::<[u8; 32]>::deserialize(d)?;
        Ok(raw.into_iter().map(Commitment::from_raw).collect())
    }
}
