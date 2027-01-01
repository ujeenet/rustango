# File storage, uploads and media

This saves files on disk, in S3 or in Azure Blob Storage behind one interface, checks uploads, and can keep a database row per file. Cargo features: `storage`, `uploads`, `media`, `storage-s3`, `storage-azure`; other names: file upload, bucket, blob, attachments, presigned URL, media library.

## When to use

- `storage`: save, load, list and delete files. `uploads`: files from a form.
- `media`: each file needs a row, a place in the admin, or upload straight from the browser.
- For your own CSS and JavaScript use static files, see [middleware](middleware.md).

## Cargo feature

All five are in `batteries`.

## Example

```rust
use std::sync::Arc;

use axum::extract::{Multipart, State};
use axum::http::StatusCode;
use rustango::storage::uploads::{save_uploads, UploadConfig};
use rustango::storage::{BoxedStorage, InMemoryStorage, Storage};

async fn upload(
    State(disk): State<BoxedStorage>,
    form: Multipart, // always the last argument
) -> Result<String, (StatusCode, String)> {
    let rules = UploadConfig::new("avatars/")
        .max_bytes(2 * 1024 * 1024)
        .allowed_extensions(&["png", "jpg", "webp"]);
    let saved = save_uploads(form, &rules, &disk)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(saved.into_iter().map(|f| f.key).collect::<Vec<_>>().join("\n"))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // LocalStorage, S3Storage and AzureBlobStorage have the same calls.
    let disk: BoxedStorage = Arc::new(InMemoryStorage::new());
    disk.save("invoices/1.txt", b"42 EUR").await?;
    assert_eq!(disk.load("invoices/1.txt").await?, b"42 EUR");

    // One page of files, in key order. `page.next` starts the next page.
    let page = disk.list("invoices/", None, 100).await?;
    assert_eq!(page.objects[0].key, "invoices/1.txt");

    let _app: axum::Router =
        axum::Router::new().route("/upload", axum::routing::post(upload)).with_state(disk);
    Ok(())
}
```

## Options

- Several disks: `[storage.disks.<name>] driver = "local" | "s3" | "azure"`, then `StorageRegistry::from_settings(&settings.storage)?`.
- Azure without a key: `identity = "workload"` (AKS) or `"managed"` on the disk, with an optional `client_id`. Not together with `account_key`.
- S3 also speaks to R2, B2 and MinIO: `S3Config::new(bucket, region).with_endpoint(..)`.
- Uploads: 10 MiB and 20 files by default; names get a random prefix.
- `MediaManager`: `save_bytes`, `begin_upload` (the browser sends the file to S3 itself), `presigned_get`.

## Errors

- `StorageError::InvalidPath`: a key such as `../x`. `UploadError::BodyTooLarge`: answer 413.

## Traps

- The upload limit of axum is 2 MB. Raise `DefaultBodyLimit` on the route too.
- Never trust the file name or the type the browser sends.
- `LocalStorage` is on one server. With several servers use S3 or Azure.
- `url(key)` is `None` until the disk has a public address.

## Full guide

[Files](https://github.com/ujeenet/rustango/blob/main/docs/files.md)
