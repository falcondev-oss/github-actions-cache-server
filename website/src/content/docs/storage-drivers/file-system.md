---
title: File system
description: 'Store self-hosted GitHub Actions caches on local disk. The default storage driver, no external service needed.'
---

Driver: `filesystem`

The File System storage driver stores the cache in the local file system of the cache server. This is the default storage driver and is used when no other storage driver is specified.

## Configuration

### `STORAGE_FILESYSTEM_PATH`

- Default: `.data/storage/filesystem`

The path to the filesystem storage location. The folder will be created if it does not exist.

The cache server process needs read and write access to this path (and permission to create it). No other permissions are required for this driver.

## Uploads and downloads

The server streams each entry from its original parts, including on repeat downloads. It also reads merged files created by older versions. No migration is needed.

While downloads are active, the server syncs each upload to disk every 8 MiB and at the end of each part. This limits writeback bursts that can stall reads on slow volumes.

The filesystem driver does not support direct downloads. `EAGER_MERGE` and `MAX_CONCURRENT_MERGES` have no effect.
