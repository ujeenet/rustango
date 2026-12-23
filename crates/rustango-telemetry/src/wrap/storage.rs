use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use rustango::storage::{
    BoxedStorage, ByteStream, ListPage, ObjectMeta, PutConditions, Storage, StorageError,
};
use tracing::Span;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

use super::{bytes, failed, part_span, watched};

/// `storage` with a span for each call, such as `storage.save`: how long it
/// took, `storage.bytes`, and `storage.hit` where a file may be missing. Never
/// a file's name or its address.
///
/// `load_stream` ends its span when the stream opens, not with the last byte.
pub fn traced_storage<S: Storage + ?Sized>(storage: Arc<S>) -> BoxedStorage {
    Arc::new(TracedStorage { inner: storage })
}

struct TracedStorage<S: ?Sized> {
    inner: Arc<S>,
}

/// Run `call` in a span named `name`. A missing file is an answer, not a failure.
async fn watch<T>(
    name: &'static str,
    call: impl Future<Output = Result<T, StorageError>>,
    facts: impl FnOnce(&Span, &T),
) -> Result<T, StorageError> {
    let span = part_span!("storage", "client", name);
    watched(span, call, |span, out| match out {
        Ok(value) => facts(span, value),
        Err(StorageError::NotFound(_)) => hit(span, false),
        Err(e) => failed(span, kind(e)),
    })
    .await
}

fn nothing<T>(_: &Span, _: &T) {}

fn hit(span: &Span, found: bool) {
    span.set_attribute("storage.hit", found);
}

fn moved<T>(len: usize) -> impl FnOnce(&Span, &T) {
    move |span, _| span.set_attribute("storage.bytes", bytes(len))
}

/// Run `sign` in a span named `name`: some disks ask for their key first.
async fn sign(name: &'static str, sign: impl Future<Output = Option<String>>) -> Option<String> {
    let span = part_span!("storage", "client", name);
    watched(span, sign, |_, _| {}).await
}

// Each method calls the same one of the inner disk, also where the trait has a
// default. `tests/wrappers_forward.rs` checks it.
#[rustango::async_trait]
impl<S: Storage + ?Sized> Storage for TracedStorage<S> {
    async fn save(&self, key: &str, data: &[u8]) -> Result<(), StorageError> {
        watch(
            "storage.save",
            self.inner.save(key, data),
            moved(data.len()),
        )
        .await
    }

    async fn save_with_content_type(
        &self,
        key: &str,
        data: &[u8],
        content_type: Option<&str>,
    ) -> Result<(), StorageError> {
        let call = self.inner.save_with_content_type(key, data, content_type);
        watch("storage.save_with_content_type", call, moved(data.len())).await
    }

    async fn load(&self, key: &str) -> Result<Vec<u8>, StorageError> {
        let facts = |span: &Span, data: &Vec<u8>| {
            hit(span, true);
            span.set_attribute("storage.bytes", bytes(data.len()));
        };
        watch("storage.load", self.inner.load(key), facts).await
    }

    async fn delete(&self, key: &str) -> Result<(), StorageError> {
        watch("storage.delete", self.inner.delete(key), nothing).await
    }

    async fn exists(&self, key: &str) -> Result<bool, StorageError> {
        let facts = |span: &Span, found: &bool| hit(span, *found);
        watch("storage.exists", self.inner.exists(key), facts).await
    }

    fn url(&self, key: &str) -> Option<String> {
        self.inner.url(key)
    }

    async fn presigned_get_url(&self, key: &str, ttl: Duration) -> Option<String> {
        let call = self.inner.presigned_get_url(key, ttl);
        sign("storage.presigned_get_url", call).await
    }

    async fn presigned_put_url(
        &self,
        key: &str,
        ttl: Duration,
        put: &PutConditions,
    ) -> Option<String> {
        let call = self.inner.presigned_put_url(key, ttl, put);
        sign("storage.presigned_put_url", call).await
    }

    async fn presigned_delete_url(&self, key: &str, ttl: Duration) -> Option<String> {
        let call = self.inner.presigned_delete_url(key, ttl);
        sign("storage.presigned_delete_url", call).await
    }

    fn presigned_put_enforces_conditions(&self) -> bool {
        self.inner.presigned_put_enforces_conditions()
    }

    fn presigned_put_headers(&self, put: &PutConditions) -> BTreeMap<String, String> {
        self.inner.presigned_put_headers(put)
    }

    async fn metadata(&self, key: &str) -> Result<Option<ObjectMeta>, StorageError> {
        let facts = |span: &Span, meta: &Option<ObjectMeta>| hit(span, meta.is_some());
        watch("storage.metadata", self.inner.metadata(key), facts).await
    }

    async fn save_stream(
        &self,
        key: &str,
        len: u64,
        body: ByteStream,
        put: &PutConditions,
    ) -> Result<(), StorageError> {
        let size = usize::try_from(len).unwrap_or(usize::MAX);
        let call = self.inner.save_stream(key, len, body, put);
        watch("storage.save_stream", call, moved(size)).await
    }

    async fn load_stream(&self, key: &str) -> Result<ByteStream, StorageError> {
        let facts = |span: &Span, _: &ByteStream| hit(span, true);
        watch("storage.load_stream", self.inner.load_stream(key), facts).await
    }

    async fn list(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<ListPage, StorageError> {
        let call = self.inner.list(prefix, after, limit);
        watch("storage.list", call, nothing).await
    }
}

fn kind(e: &StorageError) -> &'static str {
    match e {
        StorageError::NotFound(_) => "not_found",
        StorageError::InvalidPath(_) => "invalid_path",
        StorageError::Io(_) => "io",
        StorageError::Status { .. } => "status",
        _ => "other",
    }
}
