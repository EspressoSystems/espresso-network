//! Byte-centric storage interface for consensus.
//!
//! A store holds named tables of byte keys and byte values, ordered bytewise by key. All
//! writes go through [`Store::apply`], which applies a [`Batch`] atomically and durably.
//!
//! This crate performs no I/O. Backends live in crates of their own.

mod batch;
mod table;

pub mod key;

#[cfg(any(test, feature = "testing"))]
pub mod conformance;
#[cfg(any(test, feature = "testing"))]
pub mod mem;

pub use batch::{Batch, Bounds, KeyRange, Op};
pub use bytes::Bytes;
pub use table::{InvalidTableName, Table};

/// A storage backend.
pub trait Store: Send + Sync + 'static {
    type Error: std::error::Error + Send + Sync + 'static;

    /// A snapshot, which may borrow from the store.
    type Snapshot<'a>: Snapshot<Error = Self::Error> + Send
    where
        Self: 'a;

    /// Applies the operations of `batch` in order, atomically and durably.
    ///
    /// When this returns `Ok`, every operation is on disk. After an error, whether the batch
    /// was applied, entirely or not at all, is known only once the store is reopened, so the
    /// caller should stop and reopen it. The store never commits a later batch on top of a
    /// batch whose outcome is unknown.
    fn apply(&self, batch: &Batch) -> Result<(), Self::Error> {
        self.apply_with(|_| Ok::<_, Self::Error>((batch.clone(), ())))
    }

    /// Applies the batch `f` builds.
    ///
    /// `f` can read the store as of this commit: no other batch is applied between what `f` reads
    /// and its own batch.
    ///
    /// An error from `f` applies nothing and leaves the store as it was, and usable. An error of
    /// the store itself is as after [`Self::apply`]. `f` reads what is committed, not its own
    /// batch, and should be quick: other applies wait for it.
    fn apply_with<T, E>(
        &self,
        f: impl FnOnce(&Self::Snapshot<'_>) -> Result<(Batch, T), E>,
    ) -> Result<T, E>
    where
        E: From<Self::Error>;

    /// A consistent view of the store as of the latest completed `apply`.
    ///
    /// A snapshot never blocks `apply`, and later writes are invisible to it.
    fn snapshot(&self) -> Result<Self::Snapshot<'_>, Self::Error>;
}

/// A key and its value, as a range yields them.
pub type Entry<D, E> = Result<(D, D), E>;

/// A consistent read-only view of a [`Store`].
pub trait Snapshot {
    type Error: std::error::Error + Send + Sync + 'static;

    /// A key or value read from the snapshot, which it may borrow from.
    type Datum<'a>: AsRef<[u8]> + Send
    where
        Self: 'a;

    fn get(&self, table: &Table, key: &[u8]) -> Result<Option<Self::Datum<'_>>, Self::Error>;

    /// The entries of `table` whose keys lie in `keys`, in ascending key order.
    fn range(
        &self,
        table: &Table,
        keys: &KeyRange,
    ) -> Result<impl Iterator<Item = Entry<Self::Datum<'_>, Self::Error>> + Send, Self::Error>;
}
