//! A [`Store`] on redb.
//!
//! The store is a single redb file, which holds every value.

#[cfg(test)]
mod tests;

use std::{
    fs::File,
    io,
    path::{self, Path},
};

use consensus_store::{Batch, Entry, KeyRange, Op, Snapshot, Store, Table};
use redb::{
    Database, Durability, Error, OwnedAccessGuard, ReadTransaction, ReadableDatabase,
    TableDefinition, TableError,
};

type Rows = redb::ReadOnlyTable<&'static [u8], &'static [u8]>;

#[derive(Debug)]
pub struct RedbStore {
    db: Database,
}

impl RedbStore {
    /// Opens the store at `path`, creating the file if needed. Its directory must exist.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path::absolute(path.as_ref())?;
        let dir = path.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "the store path has no parent")
        })?;
        let db = Database::create(&path)?;
        File::open(dir)?.sync_all()?; // redb does not sync the directory of a new database file.
        Ok(Self { db })
    }
}

impl Store for RedbStore {
    type Error = Error;
    type Snapshot<'a> = RedbSnapshot;

    /// Applies the batch `f` builds in one redb transaction.
    ///
    /// redb runs one write transaction at a time, so a snapshot begun inside it shows exactly the
    /// state the transaction builds on. Only [`Op::DropTable`] deletes a table; the other
    /// operations create it if needed. Dropping the transaction uncommitted discards it.
    fn apply_with<T, E>(
        &self,
        f: impl FnOnce(&RedbSnapshot) -> Result<(Batch, T), E>,
    ) -> Result<T, E>
    where
        E: From<Error>,
    {
        let mut txn = self.db.begin_write().map_err(Error::from)?;
        txn.set_durability(Durability::Immediate)
            .map_err(Error::from)?;
        let snapshot = RedbSnapshot {
            txn: self.db.begin_read().map_err(Error::from)?,
        };
        let (batch, value) = f(&snapshot)?;
        drop(snapshot);
        if batch.is_empty() {
            return Ok(value);
        }
        for op in batch.ops() {
            match op {
                Op::Put { table, key, value } => {
                    let tdef = TableDefinition::<&[u8], &[u8]>::new(table.name());
                    txn.open_table(tdef)
                        .map_err(Error::from)?
                        .insert(key.as_ref(), value.as_ref())
                        .map_err(Error::from)?;
                },
                Op::Delete { table, key } => {
                    let tdef = TableDefinition::<&[u8], &[u8]>::new(table.name());
                    txn.open_table(tdef)
                        .map_err(Error::from)?
                        .remove(key.as_ref())
                        .map_err(Error::from)?;
                },
                Op::DeleteRange { table, keys } => {
                    let tdef = TableDefinition::<&[u8], &[u8]>::new(table.name());
                    if let Some(bounds) = keys.bounds() {
                        txn.open_table(tdef)
                            .map_err(Error::from)?
                            .retain_in(bounds, |_, _| false)
                            .map_err(Error::from)?;
                    }
                },
                Op::DropTable { table } => {
                    let tdef = TableDefinition::<&[u8], &[u8]>::new(table.name());
                    txn.delete_table(tdef).map_err(Error::from)?;
                },
            }
        }
        txn.commit().map_err(Error::from)?;
        Ok(value)
    }

    fn snapshot(&self) -> Result<RedbSnapshot, Error> {
        let txn = self.db.begin_read()?;
        Ok(RedbSnapshot { txn })
    }
}

pub struct RedbSnapshot {
    txn: ReadTransaction,
}

impl Snapshot for RedbSnapshot {
    type Error = Error;
    type Datum<'a> = RedbDatum;

    fn get(&self, table: &Table, key: &[u8]) -> Result<Option<RedbDatum>, Error> {
        let Some(t) = self.open(table)? else {
            return Ok(None);
        };
        Ok(t.get_owned(key)?.map(RedbDatum))
    }

    fn range(
        &self,
        table: &Table,
        keys: &KeyRange,
    ) -> Result<impl Iterator<Item = Entry<RedbDatum, Error>> + Send, Error> {
        let entries = match (self.open(table)?, keys.bounds()) {
            (Some(t), Some(bounds)) => Some(t.range_owned(bounds)?),
            _ => None,
        };
        Ok(entries.into_iter().flatten().map(|entry| {
            let (k, v) = entry?;
            Ok((RedbDatum(k), RedbDatum(v)))
        }))
    }
}

/// A key or value of a [`RedbSnapshot`].
pub struct RedbDatum(OwnedAccessGuard<&'static [u8]>);

impl AsRef<[u8]> for RedbDatum {
    fn as_ref(&self) -> &[u8] {
        self.0.value()
    }
}

impl RedbSnapshot {
    fn open(&self, table: &Table) -> Result<Option<Rows>, Error> {
        match self.txn.open_table(TableDefinition::new(table.name())) {
            Ok(t) => Ok(Some(t)),
            Err(TableError::TableDoesNotExist(_)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}
