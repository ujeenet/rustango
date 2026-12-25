//! A disk whose calls the [observer](crate::observe) hears.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use super::{BoxedStorage, ByteStream, ListPage, ObjectMeta, PutConditions, Storage, StorageError};
use crate::observe::{self, End, Part, Work};

/// `disk` with each call told to the [observer](crate::observe): what was
/// called, how it ended, and how much was moved. Never a file's name or its
/// address.
///
/// Wrap a disk you build and use yourself. One in a [`StorageRegistry`] is
/// wrapped already, and wrapping it again does nothing. Without an observer
/// it returns `disk` as it is, so install that first.
///
/// `load_stream` is over when the stream opens, not with the last byte.
///
/// [`StorageRegistry`]: super::StorageRegistry
#[must_use]
pub fn observed(disk: BoxedStorage) -> BoxedStorage {
    if !observe::wants(Part::Disks) || disk.is_observed() {
        return disk;
    }
    Arc::new(Observed { inner: disk })
}

struct Observed {
    inner: BoxedStorage,
}

/// A missing file is an answer, not a failure.
async fn watch<T, F>(
    op: &'static str,
    call: impl FnOnce() -> F,
    done: impl FnOnce(&T) -> End,
) -> Result<T, StorageError>
where
    F: Future<Output = Result<T, StorageError>>,
{
    observe::watched(observe::begin(&Work::storage(op)), call, |out| match out {
        Ok(value) => done(value),
        Err(StorageError::NotFound(_)) => End::hit(false),
        Err(e) => End::Failed(kind(e)),
    })
    .await
}

/// Some disks ask for their key before they sign.
async fn sign<F>(op: &'static str, sign: impl FnOnce() -> F) -> Option<String>
where
    F: Future<Output = Option<String>>,
{
    let watch = observe::begin(&Work::storage(op));
    observe::watched(watch, sign, |_| End::done()).await
}

fn nothing<T>(_: &T) -> End {
    End::done()
}

fn moved<T>(len: usize) -> impl FnOnce(&T) -> End {
    move |_| End::moved(len)
}

// Each method calls the same one of the inner disk, also where the trait has a
// default. `tests/observed_forward.rs` checks it.
#[async_trait::async_trait]
impl Storage for Observed {
    async fn save(&self, key: &str, data: &[u8]) -> Result<(), StorageError> {
        watch("save", || self.inner.save(key, data), moved(data.len())).await
    }

    async fn save_with_content_type(
        &self,
        key: &str,
        data: &[u8],
        content_type: Option<&str>,
    ) -> Result<(), StorageError> {
        let call = || self.inner.save_with_content_type(key, data, content_type);
        watch("save_with_content_type", call, moved(data.len())).await
    }

    async fn load(&self, key: &str) -> Result<Vec<u8>, StorageError> {
        let read = |data: &Vec<u8>| End::read(Some(data.len()));
        watch("load", || self.inner.load(key), read).await
    }

    async fn delete(&self, key: &str) -> Result<(), StorageError> {
        watch("delete", || self.inner.delete(key), nothing).await
    }

    async fn exists(&self, key: &str) -> Result<bool, StorageError> {
        watch(
            "exists",
            || self.inner.exists(key),
            |found| End::hit(*found),
        )
        .await
    }

    fn url(&self, key: &str) -> Option<String> {
        self.inner.url(key)
    }

    async fn presigned_get_url(&self, key: &str, ttl: Duration) -> Option<String> {
        let call = || self.inner.presigned_get_url(key, ttl);
        sign("presigned_get_url", call).await
    }

    async fn presigned_put_url(
        &self,
        key: &str,
        ttl: Duration,
        put: &PutConditions,
    ) -> Option<String> {
        let call = || self.inner.presigned_put_url(key, ttl, put);
        sign("presigned_put_url", call).await
    }

    async fn presigned_delete_url(&self, key: &str, ttl: Duration) -> Option<String> {
        let call = || self.inner.presigned_delete_url(key, ttl);
        sign("presigned_delete_url", call).await
    }

    fn presigned_put_enforces_conditions(&self) -> bool {
        self.inner.presigned_put_enforces_conditions()
    }

    fn presigned_put_headers(&self, put: &PutConditions) -> BTreeMap<String, String> {
        self.inner.presigned_put_headers(put)
    }

    async fn metadata(&self, key: &str) -> Result<Option<ObjectMeta>, StorageError> {
        let found = |meta: &Option<ObjectMeta>| End::hit(meta.is_some());
        watch("metadata", || self.inner.metadata(key), found).await
    }

    async fn save_stream(
        &self,
        key: &str,
        len: u64,
        body: ByteStream,
        put: &PutConditions,
    ) -> Result<(), StorageError> {
        let size = usize::try_from(len).unwrap_or(usize::MAX);
        let call = || self.inner.save_stream(key, len, body, put);
        watch("save_stream", call, moved(size)).await
    }

    async fn load_stream(&self, key: &str) -> Result<ByteStream, StorageError> {
        let found = |_: &ByteStream| End::hit(true);
        watch("load_stream", || self.inner.load_stream(key), found).await
    }

    async fn list(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<ListPage, StorageError> {
        let call = || self.inner.list(prefix, after, limit);
        watch("list", call, nothing).await
    }

    fn is_observed(&self) -> bool {
        true
    }
}

fn kind(e: &StorageError) -> &'static str {
    match e {
        StorageError::NotFound(_) => "not_found",
        StorageError::InvalidPath(_) => "invalid_path",
        StorageError::Io(_) => "io",
        StorageError::Status { .. } => "status",
    }
}
