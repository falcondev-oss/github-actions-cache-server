//! Storage on a local (or mounted) filesystem.

use std::collections::HashMap;
use std::future::Future;
use std::io::{self, IoSlice, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

use axum::body::Bytes;
use futures_util::future::BoxFuture;
use futures_util::{FutureExt as _, StreamExt as _, TryStreamExt as _, stream};
use tokio::fs;

use super::adapter::{
    ByteStream, DownloadStream, Extent, FilesystemUsage, RangeRequest, ReadError, StorageDeletion,
    StorageFolder, clamp_range,
};
use crate::error::{Failure, Result};
use crate::sharded::Sharded;

/// Bytes per write. Each is a hop to a blocking thread; larger ones make fewer of them, and each
/// upload holds at most two in memory. 256 KiB stays in L2 cache and in one allocator size class.
const WRITE_BATCH_BYTES: usize = 256 * 1024;
/// Bytes per read, the size of each of a download's two reused read buffers.
const READ_CHUNK_BYTES: usize = 256 * 1024;
/// How long an object seen to exist is trusted without asking the filesystem again.
const KNOWN_OBJECT_LIFETIME: Duration = Duration::from_mins(1);
/// Bounds the memory of remembered objects.
const MAX_KNOWN_OBJECTS: usize = 100_000;

#[derive(Debug)]
pub(crate) struct FilesystemAdapter {
    root: PathBuf,
    /// Objects recently seen to exist, so lookups skip a `stat` each. Objects never change, and
    /// deletions through this adapter evict them; the lifetime bounds deletions made elsewhere.
    known: Sharded<Instant>,
    /// Bumped whenever objects are forgotten, so a lookup that raced a deletion doesn't
    /// remember what it saw before.
    forgotten: AtomicU64,
}

fn is_not_found(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}

/// Runs blocking filesystem work on the blocking pool. It starts at once, not when awaited, so
/// callers can overlap it with async work.
#[expect(
    clippy::disallowed_methods,
    reason = "one hop per 256 KiB or per whole operation, instead of one per tokio::fs call"
)]
fn blocking<T, F>(work: F) -> impl Future<Output = io::Result<T>>
where
    F: FnOnce() -> io::Result<T> + Send + 'static,
    T: Send + 'static,
{
    let task = tokio::task::spawn_blocking(work);
    async move { task.await.map_err(io::Error::other)? }
}

/// Removes the temp file of a failed write.
async fn remove_temp(temp: &Path) {
    match fs::remove_file(temp).await {
        Err(error) if !is_not_found(&error) => {
            tracing::warn!(path = %temp.display(), %error, "failed to remove temp file");
        }
        Ok(()) | Err(_) => {}
    }
}

fn modified_ms(metadata: &std::fs::Metadata) -> io::Result<i64> {
    let modified = metadata
        .modified()?
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    Ok(i64::try_from(modified.as_millis()).unwrap_or(i64::MAX))
}

/// Writes all of `batch` with as few `writev` calls as the kernel allows, without copying it.
fn write_batch(file: &mut std::fs::File, batch: &[Bytes]) -> io::Result<()> {
    let mut slices: Vec<IoSlice<'_>> = batch.iter().map(|chunk| IoSlice::new(chunk)).collect();
    let mut slices = slices.as_mut_slice();
    IoSlice::advance_slices(&mut slices, 0);
    while !slices.is_empty() {
        match file.write_vectored(slices) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => IoSlice::advance_slices(&mut slices, written),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Moves a finished temp file to `path`, creating its folder only when it is missing.
fn publish(temp: &Path, path: &Path) -> io::Result<()> {
    match std::fs::rename(temp, path) {
        Err(error) if is_not_found(&error) => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::rename(temp, path)
        }
        renamed => renamed,
    }
}

/// The next chunks of `stream`, until they pass [`WRITE_BATCH_BYTES`], and whether the stream
/// ended. A stream of exactly that size still ends in its first batch, so it is written in one hop.
async fn next_batch(stream: &mut ByteStream) -> io::Result<(Vec<Bytes>, bool)> {
    let mut batch = Vec::new();
    let mut size = 0_usize;
    while size <= WRITE_BATCH_BYTES {
        let Some(chunk) = stream.try_next().await? else {
            return Ok((batch, true));
        };
        size = size.saturating_add(chunk.len());
        batch.push(chunk);
    }
    Ok((batch, false))
}

/// Appends `batch` to `file` on the blocking pool, creating `temp` on the first batch.
fn append(
    file: Option<std::fs::File>,
    temp: &Path,
    batch: Vec<Bytes>,
) -> impl Future<Output = io::Result<std::fs::File>> + use<> {
    let temp = temp.to_owned();
    blocking(move || {
        let mut file = match file {
            Some(file) => file,
            None => std::fs::File::create(&temp)?,
        };
        write_batch(&mut file, &batch)?;
        Ok(file)
    })
}

/// Appends the last `batch` to `file` (`temp` when `None`) and moves it to `path`, on the
/// blocking pool. Removes `temp` when that fails, even when nobody waits for it any more.
fn finish(
    file: Option<std::fs::File>,
    temp: PathBuf,
    path: PathBuf,
    batch: Vec<Bytes>,
) -> impl Future<Output = io::Result<()>> {
    blocking(move || {
        let written = file
            .map_or_else(|| std::fs::File::create(&temp), Ok)
            .and_then(|mut file| write_batch(&mut file, &batch))
            .and_then(|()| publish(&temp, &path));
        if written.is_err() {
            drop(std::fs::remove_file(&temp));
        }
        written
    })
}

/// The temp file of a write until it is published or removed. Dropped before that, as when an
/// upload's request goes away mid-stream, it removes the file in the background once the append
/// still running on the blocking pool has finished, so that append cannot recreate it.
struct Temp {
    path: PathBuf,
    /// The append running on the blocking pool, if any.
    writing: Option<BoxFuture<'static, io::Result<std::fs::File>>>,
    done: bool,
}

impl Temp {
    const fn new(path: PathBuf) -> Self {
        Self {
            path,
            writing: None,
            done: false,
        }
    }

    /// Waits for the running append; polled in place, so dropping this future still leaves the
    /// append to [`Drop`].
    async fn written(&mut self) -> io::Result<std::fs::File> {
        let writing = self
            .writing
            .as_mut()
            .ok_or_else(|| io::Error::other("no write in flight"))?;
        let file = writing.await;
        self.writing = None;
        file
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (path, writing) = (std::mem::take(&mut self.path), self.writing.take());
        drop(runtime.spawn(async move {
            if let Some(writing) = writing {
                drop(writing.await);
            }
            remove_temp(&path).await;
        }));
    }
}

/// Writes `stream` to `temp` and moves it to `path`. A stream that fits one batch is written in
/// one hop; a longer one collects its next batch while the previous one is written. Any write
/// still running has finished when this returns.
async fn write_object(mut stream: ByteStream, temp: &mut Temp, path: PathBuf) -> io::Result<()> {
    let (first, whole) = next_batch(&mut stream).await?;
    if whole {
        return finish(None, temp.path.clone(), path, first).await;
    }
    temp.writing = Some(append(None, &temp.path, first).boxed());
    loop {
        let next = next_batch(&mut stream).await;
        let file = temp.written().await?;
        let (batch, ended) = next?;
        if ended {
            return finish(Some(file), temp.path.clone(), path, batch).await;
        }
        temp.writing = Some(append(Some(file), &temp.path, batch).boxed());
    }
}

/// Reads until `buf` is full or the file ends; returns the bytes read.
fn fill(file: &mut std::fs::File, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while let Some(rest) = buf.get_mut(filled..).filter(|rest| !rest.is_empty()) {
        match file.read(rest) {
            Ok(0) => break,
            Ok(read) => filled = filled.saturating_add(read),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

/// All `left` bytes of a file that fits one chunk, in one buffer of exactly that size.
fn read_small(file: &mut std::fs::File, left: usize) -> io::Result<Bytes> {
    let mut chunk = vec![0_u8; left];
    let filled = fill(file, &mut chunk)?;
    chunk.truncate(filled);
    Ok(Bytes::from(chunk))
}

fn read_buffer() -> Arc<[u8]> {
    std::iter::repeat_n(0_u8, READ_CHUNK_BYTES).collect()
}

/// A file being read, and the bytes of it still to serve. Chunks alternate between two buffers:
/// one is being sent while the next is read into the other, and a buffer whose chunk is gone is
/// read into again instead of allocating (and page-faulting) a fresh one.
struct Reader {
    file: std::fs::File,
    left: u64,
    current: Arc<[u8]>,
    spare: Arc<[u8]>,
}

impl Reader {
    fn new(file: std::fs::File, left: u64) -> Self {
        Self {
            file,
            left,
            current: read_buffer(),
            spare: read_buffer(),
        }
    }

    /// The next chunk of up to [`READ_CHUNK_BYTES`]; empty once the file ends.
    fn read(&mut self) -> io::Result<Bytes> {
        let want =
            usize::try_from(self.left).map_or(READ_CHUNK_BYTES, |left| left.min(READ_CHUNK_BYTES));
        // A chunk of this buffer still being sent keeps it; a fresh one beats copying it.
        if Arc::get_mut(&mut self.current).is_none() {
            self.current = read_buffer();
        }
        // Unshared by now, so this never copies.
        let buf = Arc::make_mut(&mut self.current);
        let filled = fill(&mut self.file, buf.get_mut(..want).unwrap_or_default())?;
        self.left = self
            .left
            .saturating_sub(u64::try_from(filled).unwrap_or(u64::MAX));
        let chunk = Bytes::from_owner(Arc::clone(&self.current)).slice(..filled);
        std::mem::swap(&mut self.current, &mut self.spare);
        Ok(chunk)
    }

    /// Reads the next chunk on the blocking pool; `None` once the file is served.
    fn next(mut self) -> impl Future<Output = io::Result<(Bytes, Option<Self>)>> {
        blocking(move || {
            let chunk = self.read()?;
            let more = (self.left > 0 && !chunk.is_empty()).then_some(self);
            Ok((chunk, more))
        })
    }
}

/// A file served from its first chunk on: each chunk is read while the previous one is sent.
fn serve(first: Bytes, rest: Option<Reader>) -> ByteStream {
    if first.is_empty() {
        return stream::empty().boxed();
    }
    let rest = stream::unfold(rest.map(Reader::next), |reading| async move {
        match reading?.await {
            Ok((chunk, more)) if !chunk.is_empty() => Some((Ok(chunk), more.map(Reader::next))),
            Ok(_) => None,
            Err(error) => Some((Err(error), None)),
        }
    });
    stream::once(async { Ok(first) }).chain(rest).boxed()
}

/// What opening an object for reading found.
enum Opened {
    Missing,
    RangeNotSatisfiable,
    Found {
        extent: Extent,
        first: Bytes,
        rest: Option<Reader>,
    },
}

/// Opens `path`, resolves `range` and reads the first chunk, all in one hop.
fn open(path: &Path, range: Option<RangeRequest>) -> io::Result<Opened> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if is_not_found(&error) => return Ok(Opened::Missing),
        Err(error) => return Err(error),
    };
    let size = file.metadata()?.len();
    // An empty object has no satisfiable range; serving it whole (RFC 9110 §14.2) keeps the
    // answer the same on every backend.
    let (extent, left) = match range.filter(|_| size > 0) {
        None => (Extent::Whole { size }, size),
        Some(range) => {
            let Some(served) = clamp_range(range, size) else {
                return Ok(Opened::RangeNotSatisfiable);
            };
            file.seek(SeekFrom::Start(served.start))?;
            (
                Extent::Partial {
                    range: served,
                    size,
                },
                served.len(),
            )
        }
    };
    // A file of one chunk is read into a buffer of its size; a larger one into reused buffers.
    let (first, rest) = match usize::try_from(left) {
        Ok(small) if small <= READ_CHUNK_BYTES => (read_small(&mut file, small)?, None),
        _ => {
            let mut reader = Reader::new(file, left);
            let first = reader.read()?;
            let more = (reader.left > 0 && !first.is_empty()).then_some(reader);
            (first, more)
        }
    };
    Ok(Opened::Found {
        extent,
        first,
        rest,
    })
}

impl FilesystemAdapter {
    pub(crate) async fn new(root: &Path) -> Result<Self> {
        let root = std::path::absolute(root)?;
        fs::create_dir_all(&root).await?;
        Ok(Self {
            root,
            known: Sharded::default(),
            forgotten: AtomicU64::new(0),
        })
    }

    /// Resolves an object name below the root, rejecting names that escape it.
    fn safe_path(&self, name: &str) -> Result<PathBuf> {
        let mut resolved = self.root.clone();
        for component in Path::new(name).components() {
            match component {
                Component::Normal(part) => resolved.push(part),
                Component::ParentDir => {
                    resolved.pop();
                }
                Component::CurDir => {}
                Component::RootDir | Component::Prefix(_) => {
                    return Err(Failure::msg("invalid object name"));
                }
            }
        }
        if resolved.starts_with(&self.root) {
            Ok(resolved)
        } else {
            Err(Failure::msg("invalid object name"))
        }
    }

    async fn inspect(&self, folder_name: &str) -> Result<StorageFolder> {
        let mut folder = StorageFolder::empty(folder_name.to_owned());
        let mut pending = vec![self.safe_path(folder_name)?];
        while let Some(path) = pending.pop() {
            let metadata = match fs::symlink_metadata(&path).await {
                Ok(metadata) => metadata,
                Err(error) if is_not_found(&error) => continue,
                Err(error) => return Err(error.into()),
            };
            if metadata.is_symlink() {
                return Err(Failure::msg(format!(
                    "refusing to inspect symbolic link in owned storage: {}",
                    path.display()
                )));
            }
            if metadata.is_dir() {
                folder.updated_at = folder.updated_at.max(modified_ms(&metadata)?);
                let mut entries = fs::read_dir(&path).await?;
                while let Some(entry) = entries.next_entry().await? {
                    pending.push(entry.path());
                }
            } else {
                folder.add(metadata.len(), modified_ms(&metadata)?);
            }
        }
        Ok(folder)
    }

    /// Where a write goes before a rename makes it visible at once: a new top-level entry.
    /// Entries a crash orphans are unauthorized top-level storage, which cleanup reclaims after
    /// the grace period. Each write gets its own entry; a shared temp directory would stay
    /// perpetually fresh and never age out.
    fn temp_path(&self) -> Result<PathBuf> {
        self.safe_path(&format!("tmp-{}", uuid::Uuid::new_v4()))
    }

    pub(crate) async fn download_stream(
        &self,
        name: &str,
        range: Option<RangeRequest>,
    ) -> Result<DownloadStream, ReadError> {
        let path = self.safe_path(name)?;
        match blocking(move || open(&path, range))
            .await
            .map_err(Failure::from)?
        {
            Opened::Missing => Err(ReadError::NotFound(name.to_owned())),
            Opened::RangeNotSatisfiable => Err(ReadError::RangeNotSatisfiable(name.to_owned())),
            Opened::Found {
                extent,
                first,
                rest,
            } => Ok(DownloadStream {
                stream: serve(first, rest),
                extent,
            }),
        }
    }

    pub(crate) async fn upload_stream(&self, name: &str, stream: ByteStream) -> Result<()> {
        let path = self.safe_path(name)?;
        let mut temp = Temp::new(self.temp_path()?);
        let written = write_object(stream, &mut temp, path).await;
        // Nothing is writing to it any more.
        temp.done = true;
        if let Err(error) = written {
            remove_temp(&temp.path).await;
            return Err(error.into());
        }
        self.remember(name);
        Ok(())
    }

    /// Writes the concatenation of `parts` to `name`, atomically like an upload. The kernel
    /// copies the bytes (`copy_file_range`), so they never pass through this process.
    pub(crate) async fn concat(&self, parts: &[String], name: &str) -> Result<()> {
        let path = self.safe_path(name)?;
        let temp = self.temp_path()?;
        let sources = parts
            .iter()
            .map(|part| self.safe_path(part))
            .collect::<Result<Vec<_>>>()?;
        let written = {
            let temp = temp.clone();
            blocking(move || {
                let mut merged = std::fs::File::create(&temp)?;
                for source in sources {
                    io::copy(&mut std::fs::File::open(source)?, &mut merged)?;
                }
                drop(merged);
                publish(&temp, &path)
            })
            .await
        };
        if let Err(error) = written {
            remove_temp(&temp).await;
            return Err(error.into());
        }
        self.remember(name);
        Ok(())
    }

    pub(crate) async fn object_exists(&self, name: &str) -> Result<bool> {
        if self
            .known
            .read(name)
            .get(name)
            .is_some_and(|seen| seen.elapsed() < KNOWN_OBJECT_LIFETIME)
        {
            return Ok(true);
        }
        let forgotten = self.forgotten.load(Ordering::Acquire);
        let exists = fs::try_exists(self.safe_path(name)?).await?;
        if exists && self.forgotten.load(Ordering::Acquire) == forgotten {
            self.remember(name);
        }
        Ok(exists)
    }

    fn remember(&self, name: &str) {
        let max = Sharded::<Instant>::capacity_per_shard(MAX_KNOWN_OBJECTS);
        let mut known = self.known.write(name);
        if known.len() >= max {
            known.retain(|_, seen| seen.elapsed() < KNOWN_OBJECT_LIFETIME);
            if known.len() >= max {
                known.clear();
            }
        }
        known.insert(name.to_owned(), Instant::now());
    }

    /// Forgets `folder` and every object below it.
    fn forget(&self, folder: &str) {
        self.forgotten.fetch_add(1, Ordering::AcqRel);
        self.known.retain(|name, _| {
            name.strip_prefix(folder)
                .is_none_or(|rest| !rest.is_empty() && !rest.starts_with('/'))
        });
    }

    pub(crate) async fn delete_folder(&self, folder: &str) -> Result<StorageDeletion> {
        // Forgotten before and after, so a lookup racing the deletion can't keep it known.
        self.forget(folder);
        let deleted = self.remove_folder(folder).await;
        self.forget(folder);
        deleted
    }

    async fn remove_folder(&self, folder: &str) -> Result<StorageDeletion> {
        let inspected = self.inspect(folder).await?;
        let path = self.safe_path(folder)?;
        let removed = match fs::symlink_metadata(&path).await {
            Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(&path).await,
            Ok(_) => fs::remove_file(&path).await,
            Err(error) => Err(error),
        };
        match removed {
            Err(error) if !is_not_found(&error) => return Err(error.into()),
            Ok(()) | Err(_) => {}
        }
        Ok(StorageDeletion {
            objects: inspected.object_count,
            bytes: inspected.bytes,
        })
    }

    pub(crate) async fn list_folder(&self, folder: &str) -> Result<HashMap<String, u64>> {
        let path = self.safe_path(folder)?;
        let objects = blocking(move || {
            let entries = match std::fs::read_dir(path) {
                Ok(entries) => entries,
                Err(error) if is_not_found(&error) => return Ok(HashMap::new()),
                Err(error) => return Err(error),
            };
            let mut objects = HashMap::new();
            for entry in entries {
                let entry = entry?;
                let metadata = entry.metadata()?;
                if !metadata.is_dir() {
                    objects.insert(
                        entry.file_name().to_string_lossy().into_owned(),
                        metadata.len(),
                    );
                }
            }
            Ok(objects)
        })
        .await?;
        Ok(objects)
    }

    pub(crate) async fn list_storage_folders(&self) -> Result<Vec<StorageFolder>> {
        let mut entries = fs::read_dir(&self.root).await?;
        let mut folders = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            folders.push(self.inspect(&entry.file_name().to_string_lossy()).await?);
        }
        Ok(folders)
    }

    pub(crate) fn usage(&self) -> Result<FilesystemUsage> {
        let stats = rustix::fs::statvfs(&self.root).map_err(io::Error::from)?;
        let block = stats.f_frsize;
        Ok(FilesystemUsage {
            capacity_bytes: stats.f_blocks.saturating_mul(block),
            used_bytes: stats
                .f_blocks
                .saturating_sub(stats.f_bavail)
                .saturating_mul(block),
        })
    }

    pub(crate) async fn clear(&self) -> Result<()> {
        self.forget_all();
        let removed = fs::remove_dir_all(&self.root).await;
        self.forget_all();
        match removed {
            Err(error) if !is_not_found(&error) => return Err(error.into()),
            Ok(()) | Err(_) => {}
        }
        fs::create_dir_all(&self.root).await?;
        Ok(())
    }

    fn forget_all(&self) {
        self.forgotten.fetch_add(1, Ordering::AcqRel);
        self.known.retain(|_, _| false);
    }
}

#[cfg(test)]
mod tests;
