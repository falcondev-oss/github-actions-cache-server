use futures_util::stream;

use super::*;

async fn adapter() -> (tempfile::TempDir, FilesystemAdapter) {
    let dir = tempfile::tempdir().unwrap();
    let adapter = FilesystemAdapter::new(dir.path()).await.unwrap();
    (dir, adapter)
}

fn bytes(chunks: &[&'static [u8]]) -> ByteStream {
    let chunks: Vec<_> = chunks
        .iter()
        .map(|chunk| Ok(Bytes::from_static(chunk)))
        .collect();
    stream::iter(chunks).boxed()
}

async fn read_all(stream: ByteStream) -> Vec<u8> {
    stream
        .map_ok(|chunk| chunk.to_vec())
        .try_concat()
        .await
        .unwrap()
}

#[tokio::test]
async fn rejects_names_escaping_the_root() {
    let (_dir, adapter) = adapter().await;
    assert!(adapter.safe_path("../outside").is_err(), "parent escape");
    assert!(adapter.safe_path("/etc/passwd").is_err(), "absolute path");
    assert!(adapter.safe_path("a/../b").is_ok(), "stays inside");
}

#[tokio::test]
async fn uploads_atomically_and_serves_ranges() {
    let (_dir, adapter) = adapter().await;
    adapter
        .upload_stream("f/parts/0", bytes(&[b"hello ", b"world"]))
        .await
        .unwrap();

    let whole = adapter.download_stream("f/parts/0", None).await.unwrap();
    assert_eq!(whole.extent, Extent::Whole { size: 11 }, "size is reported");
    assert_eq!(read_all(whole.stream).await, b"hello world", "whole object");

    let range = RangeRequest::Indexed(6, 100);
    let ranged = adapter
        .download_stream("f/parts/0", Some(range))
        .await
        .unwrap();
    assert_eq!(read_all(ranged.stream).await, b"world", "clamped range");

    let past = RangeRequest::FromStart(11);
    assert!(
        matches!(
            adapter.download_stream("f/parts/0", Some(past)).await,
            Err(ReadError::RangeNotSatisfiable(_))
        ),
        "range past the end"
    );
    let interrupted = stream::iter([
        Ok(Bytes::from_static(b"partial")),
        Err(io::Error::other("interrupted upload")),
    ])
    .boxed();
    assert!(
        adapter
            .upload_stream("f/parts/1", interrupted)
            .await
            .is_err(),
        "upload fails"
    );
    assert!(
        !adapter.object_exists("f/parts/1").await.unwrap(),
        "a failed upload is invisible"
    );
    let folders = adapter.list_storage_folders().await.unwrap();
    assert_eq!(folders.len(), 1, "no temp entry is left behind");
}

#[tokio::test]
async fn deletes_folders_and_top_level_files() {
    let (dir, adapter) = adapter().await;
    adapter
        .upload_stream("f/parts/0", bytes(&[b"abc"]))
        .await
        .unwrap();
    adapter
        .upload_stream("f/parts/1", bytes(&[b"de"]))
        .await
        .unwrap();
    std::fs::write(dir.path().join("tmp-stale"), b"x").unwrap();

    let deleted = adapter.delete_folder("f").await.unwrap();
    assert_eq!(
        deleted,
        StorageDeletion {
            objects: 2,
            bytes: 5
        },
        "reclaimed bytes"
    );
    let file = adapter.delete_folder("tmp-stale").await.unwrap();
    assert_eq!(
        file,
        StorageDeletion {
            objects: 1,
            bytes: 1
        },
        "top-level temp file"
    );
    assert!(
        adapter.list_storage_folders().await.unwrap().is_empty(),
        "nothing left"
    );
    assert_eq!(
        adapter.delete_folder("missing").await.unwrap(),
        StorageDeletion::default(),
        "missing folder"
    );
}

#[tokio::test]
async fn streams_objects_larger_than_a_chunk() {
    let (_dir, adapter) = adapter().await;
    let data: Vec<u8> = (0..READ_CHUNK_BYTES * 3 + 12_345)
        .map(|index| u8::try_from(index % 251).unwrap())
        .collect();
    let chunks: Vec<_> = data
        .chunks(64 * 1024)
        .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
        .collect();
    adapter
        .upload_stream("f/merged", stream::iter(chunks).boxed())
        .await
        .unwrap();

    let whole = adapter.download_stream("f/merged", None).await.unwrap();
    assert_eq!(read_all(whole.stream).await, data, "whole object");
    let start = READ_CHUNK_BYTES - 7;
    let end = READ_CHUNK_BYTES * 2 + 9;
    let range = RangeRequest::Indexed(start.try_into().unwrap(), end.try_into().unwrap());
    let ranged = adapter
        .download_stream("f/merged", Some(range))
        .await
        .unwrap();
    assert_eq!(
        read_all(ranged.stream).await,
        data[start..=end],
        "a range across chunks"
    );
}

#[tokio::test]
async fn deleting_a_folder_forgets_its_objects() {
    let (_dir, adapter) = adapter().await;
    adapter
        .upload_stream("f/parts/0", bytes(&[b"abc"]))
        .await
        .unwrap();
    adapter
        .upload_stream("fg/parts/0", bytes(&[b"abc"]))
        .await
        .unwrap();
    assert!(
        adapter.object_exists("f/parts/0").await.unwrap(),
        "uploaded"
    );
    adapter.delete_folder("f").await.unwrap();
    assert!(
        !adapter.object_exists("f/parts/0").await.unwrap(),
        "deleted objects are not remembered"
    );
    assert!(
        adapter.object_exists("fg/parts/0").await.unwrap(),
        "a sibling folder sharing the prefix stays"
    );
}

#[tokio::test]
async fn a_dropped_upload_removes_its_temp_file() {
    let (dir, adapter) = adapter().await;
    let temp_files = || {
        std::fs::read_dir(dir.path())
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("tmp-")
            })
            .count()
    };
    // More than a batch, then a client that stops sending.
    let stalled = stream::once(async { Ok(Bytes::from(vec![1_u8; WRITE_BATCH_BYTES + 1])) })
        .chain(stream::pending())
        .boxed();
    let mut upload = Box::pin(adapter.upload_stream("f/parts/0", stalled));
    for _ in 0..500 {
        if tokio::time::timeout(Duration::from_millis(10), upload.as_mut())
            .await
            .is_ok()
        {
            panic!("the upload never ends");
        }
        if temp_files() > 0 {
            break;
        }
    }
    assert_eq!(temp_files(), 1, "the first batch is written");

    drop(upload);
    crate::tests::harness::eventually(|| async { temp_files() == 0 }).await;
}

#[test]
fn reuses_a_read_buffer_once_its_chunk_is_dropped() {
    let mut file = tempfile::tempfile().unwrap();
    let size = READ_CHUNK_BYTES * 4 + 100;
    let data: Vec<u8> = (0..size)
        .map(|index| u8::try_from(index % 251).unwrap())
        .collect();
    file.write_all(&data).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    let mut reader = Reader::new(file, u64::try_from(size).unwrap());

    let first = reader.read().unwrap();
    let second = reader.read().unwrap();
    assert_ne!(
        first.as_ptr(),
        second.as_ptr(),
        "the chunk being sent keeps its buffer"
    );
    let first_buffer = first.as_ptr();
    drop(first);
    let third = reader.read().unwrap();
    assert_eq!(
        third.as_ptr(),
        first_buffer,
        "a dropped chunk's buffer is read into again"
    );
    // `second` is still held, so the next read can't reuse its buffer.
    let fourth = reader.read().unwrap();
    assert_ne!(
        fourth.as_ptr(),
        second.as_ptr(),
        "a held chunk is never overwritten"
    );
    let last = reader.read().unwrap();
    assert_eq!(reader.left, 0, "the file is served");
    assert!(reader.read().unwrap().is_empty(), "nothing after the end");

    let chunks = [second, third, fourth, last];
    assert_eq!(
        chunks.iter().map(Bytes::len).collect::<Vec<_>>(),
        [READ_CHUNK_BYTES, READ_CHUNK_BYTES, READ_CHUNK_BYTES, 100],
        "full chunks, then the rest"
    );
    assert_eq!(
        chunks.concat(),
        data[READ_CHUNK_BYTES..],
        "every chunk keeps its bytes"
    );
}
