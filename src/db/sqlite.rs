//! SQLite's hot paths: restore lookups and upload checks from an in-memory index, and the writes
//! of uploads and downloads group-committed by one thread.
//!
//! SQLite has one writer. Committing each small write on its own queues every request behind
//! every other request's commit; one thread instead commits whatever is waiting in one
//! transaction. It runs the statements on its own connection, synchronously: an async driver
//! hops to its connection's thread and back for each statement.

mod index;

use std::path::Path;
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension as _, Row, TransactionBehavior, params};
use sea_orm::ActiveEnum as _;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, oneshot};

pub(crate) use self::index::CacheIndexCell;
use self::index::{CacheIndex, IndexBatch};
use super::{
    CacheEntry, Db, EntryIdentity, ReaderLeaseScope, SQLITE_BUSY_TIMEOUT, StorageLocation, Upload,
};
use crate::error::{Failure, Result};
use crate::storage::{CacheQuery, Found};

/// Writes waiting for the writer; a full queue makes requests wait instead of piling up.
const QUEUE_LENGTH: usize = 256;
/// Writes per transaction at most, so one commit never holds the writer for long.
const MAX_BATCH: usize = 64;

/// The writer thread's queue and the index it keeps current.
#[derive(Debug, Clone)]
pub(crate) struct Sqlite {
    writes: mpsc::Sender<Box<dyn Queued>>,
    index: Arc<CacheIndexCell>,
}

impl Sqlite {
    /// Starts the writer; `None` unless `db` is a SQLite file. An in-memory database lives in
    /// the pool's one connection, which no other connection can reach.
    pub(crate) fn new(db: &Db) -> Result<Option<Self>> {
        let Some(path) = &db.sqlite_file else {
            return Ok(None);
        };
        let connection = open(path)?;
        let (writes, queue) = mpsc::channel(QUEUE_LENGTH);
        let index = Arc::clone(&db.cache_index);
        let writer_index = Arc::clone(&index);
        // Runs until every sender is gone.
        drop(
            std::thread::Builder::new()
                .name("sqlite-writer".to_owned())
                .spawn(move || write_batches(connection, queue, &writer_index))?,
        );
        Ok(Some(Self { writes, index }))
    }

    async fn write<W: Write>(&self, write: W) -> Result<W::Output> {
        let (job, reply) = Job::queued(write);
        self.writes
            .send(job)
            .await
            .map_err(|_closed| Failure::msg("the SQLite writer stopped"))?;
        let written = reply
            .await
            .map_err(|_dropped| Failure::msg("the SQLite writer stopped"))?;
        Ok(written?)
    }

    /// Reads the index, after having the writer load it if needed.
    async fn read<T>(&self, read: impl Fn(&CacheIndex) -> T) -> Result<T> {
        loop {
            if let Some(read) = self.index.read_index(&read) {
                return Ok(read);
            }
            // Not kept when a write outside the writer raced the load; this read can still use it.
            let load = LoadIndex {
                index: Arc::clone(&self.index),
                generation: 0,
            };
            if let Some(index) = self.write(load).await? {
                return Ok(read(&index));
            }
        }
    }

    /// The folder and capability hash of an upload.
    pub(crate) async fn upload_capability(
        &self,
        upload_id: i64,
    ) -> Result<Option<(String, Option<String>)>> {
        self.read(|index| {
            index
                .upload(upload_id)
                .map(|upload| (upload.folder_name.clone(), upload.capability_hash.clone()))
        })
        .await
    }

    /// The upload holding a reservation.
    pub(crate) async fn reserved_upload(&self, reservation_hash: &str) -> Result<Option<Upload>> {
        self.read(|index| index.reserved_upload(reservation_hash).cloned())
            .await
    }

    /// The best match of `query`.
    pub(crate) async fn find_match(&self, query: &CacheQuery<'_>) -> Result<Option<Found>> {
        self.read(|index| index.find_match(query)).await
    }

    /// Inserts `upload`; false when its reservation is already held.
    pub(crate) async fn create_upload(&self, upload: Upload) -> Result<bool> {
        self.write(CreateUpload(upload)).await
    }

    /// Records a stored Part; false when the upload is gone.
    pub(crate) async fn finish_part(&self, upload_id: i64, at: i64) -> Result<bool> {
        self.write(FinishPart { upload_id, at }).await
    }

    /// Deletes an upload.
    pub(crate) async fn delete_upload(&self, upload_id: i64) -> Result<()> {
        self.write(DeleteUpload(upload_id)).await
    }

    /// Stores `location` and points the entry of `identity` at it, replacing the upload.
    pub(crate) async fn promote_upload(&self, promotion: Promotion) -> Result<()> {
        self.write(promotion).await
    }

    /// Takes a Storage Reader Lease on a location that has an entry, and records Cache Access.
    /// `None` when no entry points at the location.
    pub(crate) async fn start_download(
        &self,
        download: StartDownload,
    ) -> Result<Option<StorageLocation>> {
        self.write(download).await
    }

    /// Releases a Storage Reader Lease with the next commit, without waiting for it.
    pub(crate) fn release_reader_lease(&self, lease_id: String) {
        let (job, _reply) = Job::queued(ReleaseReaderLease(lease_id));
        match self.writes.try_send(job) {
            Ok(()) => {}
            Err(TrySendError::Full(job)) => {
                let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                    return;
                };
                let writes = self.writes.clone();
                drop(runtime.spawn(async move {
                    if writes.send(job).await.is_err() {
                        tracing::warn!("SQLite writer stopped before releasing a reader lease");
                    }
                }));
            }
            Err(TrySendError::Closed(_)) => {
                tracing::warn!("SQLite writer stopped before releasing a reader lease");
            }
        }
    }
}

/// The writer's connection, with the settings of the pool's (see [`Db::connect`]).
fn open(path: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open(path)?;
    connection.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
    // WAL with `synchronous = NORMAL` like the pool. Reads come from the page cache through the
    // mapping instead of copies into the connection's own cache. A checkpoint syncs the log and
    // the database file, inline in a commit; every 1000 pages (the default) that stalls the
    // writer tens of times a second under load, so it runs every 10000.
    connection.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA wal_autocheckpoint = \
         10000; PRAGMA mmap_size = 268435456; PRAGMA foreign_keys = ON;",
    )?;
    Ok(connection)
}

/// A location's columns, for [`location_from_row`]; a macro so queries embedding it stay
/// `&'static str`.
macro_rules! location_columns {
    () => {
        "s.id, s.folderName, s.partCount, s.mergeStartedAt, s.mergedAt, s.partsDeletedAt, \
         s.lastDownloadedAt, s.sizeBytes"
    };
}

/// A location from [`location_columns`], starting at column `from`.
fn location_from_row(row: &Row<'_>, from: usize) -> rusqlite::Result<StorageLocation> {
    let column = |offset: usize| from.saturating_add(offset);
    Ok(StorageLocation {
        id: row.get(column(0))?,
        folder_name: row.get(column(1))?,
        part_count: row.get(column(2))?,
        merge_started_at: row.get(column(3))?,
        merged_at: row.get(column(4))?,
        parts_deleted_at: row.get(column(5))?,
        last_downloaded_at: row.get(column(6))?,
        size_bytes: row.get(column(7))?,
    })
}

/// One write the writer runs inside its batch's transaction. Running it again after a rollback
/// must be safe.
trait Write: Send + 'static {
    type Output: Send + 'static;

    fn run(&mut self, tx: &Connection) -> rusqlite::Result<Self::Output>;

    /// Applies the committed write to the index. The writer calls it in commit order, before
    /// the waiter gets the output.
    fn committed(&self, output: Self::Output, _index: &mut IndexBatch<'_>) -> Self::Output {
        output
    }
}

/// A queued [`Write`] and whoever waits for it.
trait Queued: Send {
    fn run(&mut self, tx: &Connection) -> rusqlite::Result<()>;

    /// Applies the write to the index once its transaction committed.
    fn committed(&mut self, index: &mut IndexBatch<'_>);

    /// Hands the output to the waiter once its transaction ended as `committed`.
    fn deliver(self: Box<Self>, committed: rusqlite::Result<()>);
}

struct Job<W: Write> {
    write: W,
    output: Option<W::Output>,
    reply: oneshot::Sender<rusqlite::Result<W::Output>>,
}

impl<W: Write> Job<W> {
    fn queued(
        write: W,
    ) -> (
        Box<dyn Queued>,
        oneshot::Receiver<rusqlite::Result<W::Output>>,
    ) {
        let (reply, receiver) = oneshot::channel();
        let job = Self {
            write,
            output: None,
            reply,
        };
        (Box::new(job), receiver)
    }
}

impl<W: Write> Queued for Job<W> {
    fn run(&mut self, tx: &Connection) -> rusqlite::Result<()> {
        self.output = Some(self.write.run(tx)?);
        Ok(())
    }

    fn committed(&mut self, index: &mut IndexBatch<'_>) {
        self.output = self
            .output
            .take()
            .map(|output| self.write.committed(output, index));
    }

    fn deliver(self: Box<Self>, committed: rusqlite::Result<()>) {
        let Self { output, reply, .. } = *self;
        let result = committed.and_then(|()| output.ok_or(rusqlite::Error::QueryReturnedNoRows));
        if let Err(Err(error)) = reply.send(result) {
            tracing::warn!(%error, "SQLite write failed");
        }
    }
}

impl std::fmt::Debug for dyn Queued {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Queued")
    }
}

/// Commits the queued writes in batches until every sender is gone.
fn write_batches(
    mut connection: Connection,
    mut queue: mpsc::Receiver<Box<dyn Queued>>,
    index: &CacheIndexCell,
) {
    while let Some(first) = queue.blocking_recv() {
        let mut batch = Vec::with_capacity(MAX_BATCH);
        batch.push(first);
        // Writes queued while the last batch committed join this one.
        while batch.len() < MAX_BATCH {
            let Ok(job) = queue.try_recv() else {
                break;
            };
            batch.push(job);
        }
        match run_batch(&mut connection, &mut batch) {
            Ok(()) => {
                // One lock for the whole batch; waiters get their output once it is released.
                let mut locked = index.batch();
                for job in &mut batch {
                    job.committed(&mut locked);
                }
                drop(locked);
                for job in batch {
                    job.deliver(Ok(()));
                }
            }
            Err(error) if batch.len() == 1 => {
                if let Some(job) = batch.pop() {
                    job.deliver(Err(error));
                }
            }
            // One failing write must not fail the others: each runs again on its own.
            Err(error) => {
                let writes = batch.len();
                tracing::warn!(%error, writes, "retrying a failed SQLite batch one by one");
                for mut job in batch {
                    let committed = run_batch(&mut connection, std::slice::from_mut(&mut job));
                    if committed.is_ok() {
                        job.committed(&mut index.batch());
                    }
                    job.deliver(committed);
                }
            }
        }
    }
}

/// Runs `jobs` in one transaction and commits; rolls back on the first failure.
fn run_batch(connection: &mut Connection, jobs: &mut [Box<dyn Queued>]) -> rusqlite::Result<()> {
    // Takes the write lock up front instead of upgrading to it at the first write.
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for job in jobs {
        // Dropping `tx` rolls it back.
        job.run(&tx)?;
    }
    tx.commit()
}

/// Reads every cache entry with its location, and every upload, unless already loaded.
struct LoadIndex {
    index: Arc<CacheIndexCell>,
    generation: u64,
}

impl Write for LoadIndex {
    /// The index, if loaded.
    type Output = Option<CacheIndex>;

    fn run(&mut self, tx: &Connection) -> rusqlite::Result<Option<CacheIndex>> {
        // Lookups queued while the index was unloaded each ask for it.
        if self.index.read_index(|_| ()).is_some() {
            return Ok(None);
        }
        self.generation = self.index.generation();
        let mut index = CacheIndex::default();
        let mut entries = tx.prepare_cached(concat!(
            "SELECT c.id, c.key, c.version, c.scope, c.repoId, c.updatedAt, c.locationId, ",
            location_columns!(),
            " FROM cache_entries c LEFT JOIN storage_locations s ON s.id = c.locationId"
        ))?;
        let mut entry_rows = entries.query([])?;
        while let Some(row) = entry_rows.next()? {
            if row.get::<_, Option<String>>(7)?.is_some() {
                index.insert_location(location_from_row(row, 7)?);
            }
            index.insert_entry(CacheEntry {
                id: row.get(0)?,
                key: row.get(1)?,
                version: row.get(2)?,
                scope: row.get(3)?,
                repo_id: row.get(4)?,
                updated_at: row.get(5)?,
                location_id: row.get(6)?,
            });
        }
        let mut uploads = tx.prepare_cached(
            "SELECT id, key, version, scope, repoId, createdAt, lastPartUploadedAt, \
             startedPartUploadCount, finishedPartUploadCount, folderName, reservationHash, \
             capabilityHash FROM uploads",
        )?;
        let mut upload_rows = uploads.query([])?;
        while let Some(row) = upload_rows.next()? {
            index.insert_upload(Upload {
                id: row.get(0)?,
                key: row.get(1)?,
                version: row.get(2)?,
                scope: row.get(3)?,
                repo_id: row.get(4)?,
                created_at: row.get(5)?,
                last_part_uploaded_at: row.get(6)?,
                started_part_upload_count: row.get(7)?,
                finished_part_upload_count: row.get(8)?,
                folder_name: row.get(9)?,
                reservation_hash: row.get(10)?,
                capability_hash: row.get(11)?,
            });
        }
        Ok(Some(index))
    }

    fn committed(
        &self,
        output: Option<CacheIndex>,
        index: &mut IndexBatch<'_>,
    ) -> Option<CacheIndex> {
        index.install(output?, self.generation)
    }
}

struct CreateUpload(Upload);

impl Write for CreateUpload {
    type Output = bool;

    fn run(&mut self, tx: &Connection) -> rusqlite::Result<bool> {
        let upload = &self.0;
        // A held reservation (or a colliding id) ignores the insert instead of failing the batch.
        let inserted = tx
            .prepare_cached(
                "INSERT OR IGNORE INTO uploads (id, key, version, scope, repoId, createdAt, \
                 lastPartUploadedAt, startedPartUploadCount, finishedPartUploadCount, \
                 folderName, reservationHash, capabilityHash) VALUES (?1, ?2, ?3, ?4, ?5, ?6, \
                 ?7, ?8, ?9, ?10, ?11, ?12)",
            )?
            .execute(params![
                upload.id,
                upload.key,
                upload.version,
                upload.scope,
                upload.repo_id,
                upload.created_at,
                upload.last_part_uploaded_at,
                upload.started_part_upload_count,
                upload.finished_part_upload_count,
                upload.folder_name,
                upload.reservation_hash,
                upload.capability_hash,
            ])?;
        Ok(inserted > 0)
    }

    fn committed(&self, output: bool, index: &mut IndexBatch<'_>) -> bool {
        let inserted = output;
        if inserted {
            index.update(|index| index.insert_upload(self.0.clone()));
        }
        inserted
    }
}

struct FinishPart {
    upload_id: i64,
    at: i64,
}

impl Write for FinishPart {
    type Output = bool;

    fn run(&mut self, tx: &Connection) -> rusqlite::Result<bool> {
        // Parts still streaming are counted in memory, so a Part is counted started and finished
        // at once.
        let updated = tx
            .prepare_cached(
                "UPDATE uploads SET startedPartUploadCount = startedPartUploadCount + 1, \
                 finishedPartUploadCount = finishedPartUploadCount + 1, lastPartUploadedAt = ?1 \
                 WHERE id = ?2",
            )?
            .execute(params![self.at, self.upload_id])?;
        Ok(updated > 0)
    }

    fn committed(&self, output: bool, index: &mut IndexBatch<'_>) -> bool {
        let updated = output;
        if updated {
            index.update(|index| index.finish_part(self.upload_id, self.at));
        }
        updated
    }
}

struct DeleteUpload(i64);

impl Write for DeleteUpload {
    type Output = ();

    fn run(&mut self, tx: &Connection) -> rusqlite::Result<()> {
        tx.prepare_cached("DELETE FROM uploads WHERE id = ?1")?
            .execute([self.0])?;
        Ok(())
    }

    fn committed(&self, output: (), index: &mut IndexBatch<'_>) {
        let () = output;
        index.update(|index| index.remove_upload(self.0));
    }
}

/// A completed upload becoming `location`, under the entry of `identity`.
#[derive(Debug)]
pub(crate) struct Promotion {
    pub(crate) identity: EntryIdentity,
    pub(crate) upload_id: i64,
    pub(crate) location: StorageLocation,
    pub(crate) updated_at: i64,
    /// The id of the entry pointing at the location: given for a new entry, replaced with the
    /// existing entry's id when `identity` has one.
    pub(crate) entry_id: String,
}

impl Write for Promotion {
    type Output = ();

    fn run(&mut self, tx: &Connection) -> rusqlite::Result<()> {
        let location = &self.location;
        tx.prepare_cached(
            "INSERT INTO storage_locations (id, folderName, partCount, mergeStartedAt, mergedAt, \
             partsDeletedAt, lastDownloadedAt, sizeBytes) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?
        .execute(params![
            location.id,
            location.folder_name,
            location.part_count,
            location.merge_started_at,
            location.merged_at,
            location.parts_deleted_at,
            location.last_downloaded_at,
            location.size_bytes,
        ])?;
        let identity = &self.identity;
        // Repoints the entry of `identity` that has a location; there is none for a new key.
        let repointed: Option<String> = tx
            .prepare_cached(
                "UPDATE cache_entries SET updatedAt = ?1, locationId = ?2 WHERE id = (SELECT c.id \
                 FROM cache_entries c INNER JOIN storage_locations s ON s.id = c.locationId \
                 WHERE c.key = ?3 AND c.version = ?4 AND c.scope = ?5 AND c.repoId = ?6 LIMIT \
                 1) RETURNING id",
            )?
            .query_row(
                params![
                    self.updated_at,
                    location.id,
                    identity.key,
                    identity.version,
                    identity.scope,
                    identity.repo_id,
                ],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = repointed {
            self.entry_id = id;
        } else {
            tx.prepare_cached(
                "INSERT INTO cache_entries (id, key, version, scope, repoId, updatedAt, \
                 locationId) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?
            .execute(params![
                self.entry_id,
                identity.key,
                identity.version,
                identity.scope,
                identity.repo_id,
                self.updated_at,
                location.id,
            ])?;
        }
        tx.prepare_cached("DELETE FROM uploads WHERE id = ?1")?
            .execute([self.upload_id])?;
        Ok(())
    }

    fn committed(&self, output: (), index: &mut IndexBatch<'_>) {
        let () = output;
        index.update(|index| {
            index.remove_upload(self.upload_id);
            index.insert_location(self.location.clone());
            let identity = &self.identity;
            index.insert_entry(CacheEntry {
                id: self.entry_id.clone(),
                key: identity.key.clone(),
                version: identity.version.clone(),
                scope: identity.scope.clone(),
                repo_id: identity.repo_id.clone(),
                updated_at: self.updated_at,
                location_id: self.location.id.clone(),
            });
        });
    }
}

/// A download of a location under a new Storage Reader Lease.
#[derive(Debug)]
pub(crate) struct StartDownload {
    pub(crate) location_id: String,
    pub(crate) lease_id: String,
    pub(crate) lease_expires_at: i64,
    /// What the lease protects of the location found.
    pub(crate) lease_scope: fn(&StorageLocation) -> ReaderLeaseScope,
    pub(crate) at: i64,
}

impl Write for StartDownload {
    type Output = Option<StorageLocation>;

    fn run(&mut self, tx: &Connection) -> rusqlite::Result<Option<StorageLocation>> {
        let Some(location) = tx
            .prepare_cached(concat!(
                "SELECT ",
                location_columns!(),
                " FROM storage_locations s INNER JOIN cache_entries c ON c.locationId = s.id \
                 WHERE s.id = ?1 LIMIT 1"
            ))?
            .query_row([&self.location_id], |row| location_from_row(row, 0))
            .optional()?
        else {
            return Ok(None);
        };
        tx.prepare_cached(
            "INSERT INTO storage_reader_leases (id, storageLocationId, scope, expiresAt) VALUES \
             (?1, ?2, ?3, ?4)",
        )?
        .execute(params![
            self.lease_id,
            location.id,
            (self.lease_scope)(&location).to_value(),
            self.lease_expires_at,
        ])?;
        tx.prepare_cached("UPDATE storage_locations SET lastDownloadedAt = ?1 WHERE id = ?2")?
            .execute(params![self.at, location.id])?;
        Ok(Some(location))
    }
}

struct ReleaseReaderLease(String);

impl Write for ReleaseReaderLease {
    type Output = ();

    fn run(&mut self, tx: &Connection) -> rusqlite::Result<()> {
        tx.prepare_cached("DELETE FROM storage_reader_leases WHERE id = ?1")?
            .execute([&self.0])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
