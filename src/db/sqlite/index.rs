//! SQLite's cache entries and uploads in memory, so a restore lookup or an upload request takes a
//! read lock instead of a database round trip. Only this process writes a SQLite database, so
//! every write can keep it current: [`Sqlite`](super::Sqlite)'s writer updates it in place after
//! each commit, and any other write drops it until the next read reloads it.

use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::db::{CacheEntry, StorageLocation, Upload};
use crate::storage::{CacheQuery, Found, Located, MatchType};

/// Entries of one repository, version and scope by key, each key's newest first.
type Keys = BTreeMap<String, Vec<Arc<CacheEntry>>>;

/// Every cache entry with the storage location it points at, and every upload.
///
/// A location's `lastDownloadedAt` and `mergeStartedAt` go stale between reloads; lookups read
/// neither.
#[derive(Debug, Default)]
pub(crate) struct CacheIndex {
    /// By repository, version and scope.
    entries: HashMap<String, HashMap<String, HashMap<String, Keys>>>,
    locations: HashMap<String, Arc<Located>>,
    uploads: HashMap<i64, Upload>,
    /// Upload ids by reservation hash.
    reservations: HashMap<String, i64>,
}

impl CacheIndex {
    pub(crate) fn insert_location(&mut self, location: StorageLocation) {
        self.locations
            .insert(location.id.clone(), Arc::new(Located::new(location)));
    }

    /// Adds `entry`, replacing the entry with its id.
    pub(crate) fn insert_entry(&mut self, entry: CacheEntry) {
        let same_key = self
            .entries
            .entry(entry.repo_id.clone())
            .or_default()
            .entry(entry.version.clone())
            .or_default()
            .entry(entry.scope.clone())
            .or_default()
            .entry(entry.key.clone())
            .or_default();
        same_key.retain(|other| other.id != entry.id);
        let at = same_key.partition_point(|other| other.updated_at >= entry.updated_at);
        same_key.insert(at, Arc::new(entry));
    }

    pub(crate) fn insert_upload(&mut self, upload: Upload) {
        if let Some(hash) = &upload.reservation_hash {
            self.reservations.insert(hash.clone(), upload.id);
        }
        self.uploads.insert(upload.id, upload);
    }

    pub(crate) fn remove_upload(&mut self, id: i64) {
        let Some(upload) = self.uploads.remove(&id) else {
            return;
        };
        if let Some(hash) = upload.reservation_hash
            && self.reservations.get(&hash) == Some(&id)
        {
            self.reservations.remove(&hash);
        }
    }

    /// Counts a stored Part of upload `id`, uploaded `at`.
    pub(crate) fn finish_part(&mut self, id: i64, at: i64) {
        if let Some(upload) = self.uploads.get_mut(&id) {
            upload.started_part_upload_count = upload.started_part_upload_count.saturating_add(1);
            upload.finished_part_upload_count = upload.finished_part_upload_count.saturating_add(1);
            upload.last_part_uploaded_at = Some(at);
        }
    }

    pub(crate) fn upload(&self, id: i64) -> Option<&Upload> {
        self.uploads.get(&id)
    }

    pub(crate) fn reserved_upload(&self, reservation_hash: &str) -> Option<&Upload> {
        self.uploads.get(self.reservations.get(reservation_hash)?)
    }

    /// Matches like GitHub: scopes in order; within a scope the primary key, then each restore
    /// key; for each key an exact match before the newest entry it prefixes.
    pub(crate) fn find_match(&self, query: &CacheQuery<'_>) -> Option<Found> {
        let scopes = self.entries.get(query.repo_id)?.get(&query.version)?;
        let keys = std::iter::once(&query.primary_key).chain(&query.restore_keys);
        for keyed in query.scopes.iter().filter_map(|scope| scopes.get(scope)) {
            for (index, key) in keys.clone().enumerate() {
                let (exact, prefixed) = if index == 0 {
                    (MatchType::ExactPrimary, MatchType::PrefixedPrimary)
                } else {
                    (MatchType::ExactRestore, MatchType::PrefixedRestore)
                };
                // Keys sort after their prefix, so an exact match comes first.
                let mut prefixing = keyed
                    .range::<str, _>((Bound::Included(key.as_str()), Bound::Unbounded))
                    .take_while(|(other, _)| other.starts_with(key.as_str()))
                    .peekable();
                if let Some(entry) = prefixing
                    .next_if(|(other, _)| *other == key)
                    .and_then(|(_, same)| same.first())
                {
                    return Some(self.found(entry, exact));
                }
                let newest = prefixing
                    .filter_map(|(_, same)| same.first())
                    .max_by_key(|entry| entry.updated_at);
                if let Some(entry) = newest {
                    return Some(self.found(entry, prefixed));
                }
            }
        }
        None
    }

    fn found(&self, entry: &Arc<CacheEntry>, match_type: MatchType) -> Found {
        Found {
            entry: Arc::clone(entry),
            match_type,
            location: self.locations.get(&entry.location_id).map(Arc::clone),
        }
    }
}

/// The [`CacheIndex`] once loaded. Writes made outside [`Sqlite`](super::Sqlite)'s writer bump
/// the generation, so a load that read the database before such a write committed is never kept.
#[derive(Debug, Default)]
pub(crate) struct CacheIndexCell(RwLock<Slot>);

#[derive(Debug, Default)]
struct Slot {
    index: Option<CacheIndex>,
    generation: u64,
}

impl CacheIndexCell {
    fn read(&self) -> RwLockReadGuard<'_, Slot> {
        // A panicking holder leaves at worst a dropped or complete index.
        self.0.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Slot> {
        self.0.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads the loaded index; `None` when none is loaded.
    pub(crate) fn read_index<T>(&self, read: impl FnOnce(&CacheIndex) -> T) -> Option<T> {
        self.read().index.as_ref().map(read)
    }

    /// Read before loading, and passed to [`Self::install`] after.
    pub(crate) fn generation(&self) -> u64 {
        self.read().generation
    }

    /// Drops the index after a write committed outside the writer.
    pub(crate) fn invalidate(&self) {
        let mut slot = self.write();
        slot.index = None;
        slot.generation = slot.generation.wrapping_add(1);
    }

    /// The write lock for applying one committed batch; taken at its first use and held until
    /// dropped, so a batch takes it at most once.
    pub(crate) const fn batch(&self) -> IndexBatch<'_> {
        IndexBatch {
            cell: self,
            slot: None,
        }
    }
}

/// [`CacheIndexCell`]'s write lock while [`Sqlite`](super::Sqlite)'s writer applies a batch.
#[derive(Debug)]
pub(crate) struct IndexBatch<'cell> {
    cell: &'cell CacheIndexCell,
    slot: Option<RwLockWriteGuard<'cell, Slot>>,
}

impl IndexBatch<'_> {
    fn slot(&mut self) -> &mut Slot {
        let cell = self.cell;
        self.slot.get_or_insert_with(|| cell.write())
    }

    /// Keeps `index`, loaded at `generation`, unless a write happened since or another load
    /// won; hands it back when not kept.
    pub(crate) fn install(&mut self, index: CacheIndex, generation: u64) -> Option<CacheIndex> {
        let slot = self.slot();
        if slot.generation != generation || slot.index.is_some() {
            return Some(index);
        }
        slot.index = Some(index);
        None
    }

    /// Applies a write the writer committed to the index, if loaded. Only the writer loads
    /// and updates the index, so no load can miss this write.
    pub(crate) fn update(&mut self, write: impl FnOnce(&mut CacheIndex)) {
        if let Some(index) = &mut self.slot().index {
            write(index);
        }
    }
}

#[cfg(test)]
mod tests;
