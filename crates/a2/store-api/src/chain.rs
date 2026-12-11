//! The chain as the store keeps it.

use std::time::SystemTime;

use bytes::Bytes;
use committable::Commitment;
use espresso_types::{Header, Leaf2, NamespaceId, SeqTypes, Transaction};
use hotshot_types::{
    data::{BlockNumber, VidCommitment, VidCommon},
    simple_certificate::{Certificate1, Certificate2, LightClientStateUpdateCertificateV2},
};
use serde::{Deserialize, Serialize};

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
    /// True for a height from the decide log, or one whose certificates were checked from a peer
    /// that knew them. A height without it may lack certificates it has.
    pub certs_known: bool,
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
    /// A record leaves out the payload index, so [`Parts::payload_index`] is `None`.
    pub fn parts(&self) -> anyhow::Result<Parts> {
        let mut decoded = Parts::default();
        for (part, bytes) in &self.parts {
            match part {
                Part::VidCommon => decoded.vid_common = Some(decode(bytes)?),
                Part::Cert2 => decoded.cert2 = Some(decode(bytes)?),
                Part::StateCert => decoded.state_cert = Some(decode(bytes)?),
                Part::CertsKnown => decoded.certs_known = true,
                Part::PayloadInfo => decoded.payload_info = Some(decode(bytes)?),
                // Kept in the form its queries need, and not read back.
                Part::Index => {},
            }
        }
        Ok(decoded)
    }
}

/// What the store finds a height by: a commitment, or a time.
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
}

impl Part {
    /// Every part, in [`Part`] order.
    pub const ALL: [Part; 6] = [
        Self::VidCommon,
        Self::Cert2,
        Self::StateCert,
        Self::CertsKnown,
        Self::PayloadInfo,
        Self::Index,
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
/// namespace and the whole payload hold.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayloadIndex {
    /// Each transaction's hash, at its position in the block.
    #[serde(with = "raw_commitments")]
    pub transactions: Vec<Commitment<Transaction>>,

    /// Each namespace with transactions, by id.
    pub namespaces: Vec<(NamespaceId, Totals)>,

    /// The whole payload.
    pub total: Totals,
}

/// Serializes commitments as their 32 bytes each.
///
/// The serde impl of [`Commitment`] goes through tagged base64, which would store a tag with every
/// commitment.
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
