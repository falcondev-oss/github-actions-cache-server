---
title: Alibaba Cloud OSS
description: Store caches in a private Alibaba Cloud OSS bucket and restore them directly from ECS runners over the internal network.
---

Set these variables on the cache server. Use the region ID without the `oss-` prefix.

```yaml title="docker-compose.yml"
environment:
  STORAGE_DRIVER: oss
  STORAGE_OSS_BUCKET: my-private-cache
  STORAGE_OSS_REGION: cn-hangzhou
  OSS_ACCESS_KEY_ID: ${OSS_ACCESS_KEY_ID}
  OSS_ACCESS_KEY_SECRET: ${OSS_ACCESS_KEY_SECRET}
  OSS_SECURITY_TOKEN: ${OSS_SECURITY_TOKEN}
  ENABLE_DIRECT_DOWNLOADS: 'true'
```

For temporary STS credentials, supply all three credential values and restart the server with fresh values before they expire. Omit `OSS_SECURITY_TOKEN` for long-lived keys. Allow the server to list the bucket and to read, write, delete and abort multipart uploads under `gh-actions-cache/`.

The driver uses [OSS's S3-compatible API](https://www.alibabacloud.com/help/en/oss/developer-reference/use-aws-sdks-to-access-oss) with AWS Signature V4. The example uses `https://my-private-cache.s3.oss-cn-hangzhou-internal.aliyuncs.com`. Set `STORAGE_OSS_PUBLIC_ENDPOINT=true` to remove `-internal`. This keeps the bucket private. Alibaba restricts default public endpoints for some mainland China accounts that require a custom domain.

With [direct downloads](/configuration#enable_direct_downloads), both the server and runners must reach the endpoint. Runners get a presigned URL for a single part or a completed merge. They can send a standard `Range` header across former part boundaries without signing it. Keep URLs private. They include the session token when using STS and expire no later than the credentials.

The server streams unmerged multipart entries. Set [`EAGER_MERGE=true`](/configuration#eager_merge) to start merging after upload. Leave direct downloads off for BuildKit, which uses `x-ms-range`.
