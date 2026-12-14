use super::*;
use crate::config::DbConfig;

fn upload(id: i64) -> Upload {
    Upload {
        id,
        key: format!("key-{id}"),
        version: "v".to_owned(),
        scope: "s".to_owned(),
        repo_id: "r".to_owned(),
        created_at: 0,
        last_part_uploaded_at: None,
        started_part_upload_count: 0,
        finished_part_upload_count: 0,
        folder_name: format!("folder-{id}"),
        reservation_hash: Some(format!("{id:064}")),
        capability_hash: None,
    }
}

/// A batch with a failing write still commits the other writes in it.
#[tokio::test]
async fn a_failing_write_does_not_fail_its_batch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let (_db, _) = Db::connect(&DbConfig::Sqlite { path: path.clone() })
        .await
        .unwrap();
    let connection = open(&path).unwrap();
    connection
        .execute_batch(
            "INSERT INTO storage_locations (id, folderName, partCount) VALUES ('l', 'f', 1); \
             INSERT INTO storage_reader_leases (id, storageLocationId, scope, expiresAt) VALUES \
             ('kept', 'l', 'parts', 0); CREATE TRIGGER keep_leases BEFORE DELETE ON \
             storage_reader_leases BEGIN SELECT RAISE(ABORT, 'refused'); END",
        )
        .unwrap();
    let (writes, queue) = mpsc::channel(QUEUE_LENGTH);
    let (created, created_done) = Job::queued(CreateUpload(upload(1)));
    let (failing, failing_done) = Job::queued(ReleaseReaderLease("kept".to_owned()));
    let (duplicate, duplicate_done) = Job::queued(CreateUpload(upload(1)));
    // Queued before the writer starts, so they share one batch.
    for job in [created, failing, duplicate] {
        writes.send(job).await.unwrap();
    }
    let index = CacheIndexCell::default();
    let thread = std::thread::spawn(move || {
        write_batches(connection, queue, &index);
        index
    });

    assert!(
        created_done.await.unwrap().unwrap(),
        "the upload is created"
    );
    assert!(
        failing_done.await.unwrap().is_err(),
        "the failing write fails"
    );
    assert!(
        !duplicate_done.await.unwrap().unwrap(),
        "a held reservation is reported, not failed"
    );
    drop(writes);
    drop(thread.join().unwrap());
    let uploads: i64 = open(&path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM uploads", [], |row| row.get(0))
        .unwrap();
    assert_eq!(uploads, 1, "the batch's other writes are committed");
}
