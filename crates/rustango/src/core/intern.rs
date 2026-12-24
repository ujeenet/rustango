//! Schemas built at runtime and leaked as `&'static`, shared by content.
//!
//! Each consumer owns one [`Interner`] with its own byte budget, so one
//! cannot starve another. A full interner still serves known shapes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use sha2::{Digest, Sha256};

use super::{FieldSchema, ModelSchema};

/// The intern key: sha256 over `parts`, each closed by a `0` byte.
pub(crate) fn key(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
        h.update([0]);
    }
    h.finalize().into()
}

/// Bytes every interner of the process leaked, for a test.
#[cfg(all(feature = "_dynmodels", feature = "testkit"))]
pub(crate) static LEAKED: AtomicUsize = AtomicUsize::new(0);

/// One consumer's interned schemas and leaked-byte budget.
pub(crate) struct Interner {
    label: &'static str,
    cap: AtomicUsize,
    used: AtomicUsize,
    warned: AtomicBool,
    cache: OnceLock<Mutex<HashMap<[u8; 32], &'static ModelSchema>>>,
}

/// A new shape would pass the interner's byte cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the `{label}` schema interner is full ({cap} bytes)")]
pub(crate) struct Full {
    pub(crate) label: &'static str,
    pub(crate) cap: usize,
}

/// Leaks for one build, counting every byte.
pub(crate) struct Leak {
    bytes: usize,
}

impl Leak {
    pub(crate) fn str(&mut self, s: &str) -> &'static str {
        self.bytes += s.len();
        Box::leak(s.to_owned().into_boxed_str())
    }

    pub(crate) fn slice<T>(&mut self, v: Vec<T>) -> &'static [T] {
        self.bytes += std::mem::size_of::<T>() * v.len();
        Box::leak(v.into_boxed_slice())
    }

    pub(crate) fn fields(&mut self, v: Vec<FieldSchema>) -> &'static [FieldSchema] {
        self.slice(v)
    }

    pub(crate) fn schema(&mut self, s: ModelSchema) -> &'static ModelSchema {
        self.bytes += std::mem::size_of::<ModelSchema>();
        Box::leak(Box::new(s))
    }
}

/// Error of [`Interner::get_or_build`]: full, or the build's own.
#[derive(Debug)]
pub(crate) enum InternError<E> {
    Full(Full),
    Build(E),
}

impl Interner {
    pub(crate) const fn new(label: &'static str, cap: usize) -> Self {
        Self {
            label,
            cap: AtomicUsize::new(cap),
            used: AtomicUsize::new(0),
            warned: AtomicBool::new(false),
            cache: OnceLock::new(),
        }
    }

    /// Bytes leaked so far.
    pub(crate) fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }

    /// Whether `bytes` more still fit under the cap.
    #[cfg(feature = "_dynmodels")]
    pub(crate) fn has_room(&self, bytes: usize) -> bool {
        self.used().saturating_add(bytes) <= self.cap.load(Ordering::Relaxed)
    }

    /// The schema under `key`, built once. Check and add run under one
    /// lock; a full interner refuses new keys before `build` runs.
    pub(crate) fn get_or_build<E>(
        &self,
        key: [u8; 32],
        build: impl FnOnce(&mut Leak) -> Result<ModelSchema, E>,
    ) -> Result<&'static ModelSchema, InternError<E>> {
        let mut cache = self
            .cache
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(schema) = cache.get(&key) {
            return Ok(schema);
        }
        let cap = self.cap.load(Ordering::Relaxed);
        if self.used() >= cap {
            return Err(InternError::Full(Full {
                label: self.label,
                cap,
            }));
        }
        let mut leak = Leak { bytes: 0 };
        let schema = build(&mut leak).map_err(InternError::Build)?;
        let schema = leak.schema(schema);
        #[cfg(all(feature = "_dynmodels", feature = "testkit"))]
        LEAKED.fetch_add(leak.bytes, Ordering::Relaxed);
        let used = self.used.fetch_add(leak.bytes, Ordering::Relaxed) + leak.bytes;
        if used >= cap / 5 * 4 && !self.warned.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                target: "rustango::intern",
                interner = self.label,
                used,
                cap,
                "schema interner is 80% full; new shapes are refused at the cap"
            );
        }
        cache.insert(key, schema);
        Ok(schema)
    }

    /// Set the cap for a test, returning the old one.
    #[cfg(any(test, all(feature = "_dynmodels", feature = "testkit")))]
    pub(crate) fn set_cap(&self, cap: usize) -> usize {
        self.cap.swap(cap, Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::FieldType;

    fn shape(leak: &mut Leak, table: &str) -> ModelSchema {
        let col = leak.str("id");
        let mut f = FieldSchema::new(col, col, FieldType::I64);
        f.primary_key = true;
        let mut s = ModelSchema::new(leak.str("__test:t"), leak.str(table));
        s.fields = leak.fields(vec![f]);
        s
    }

    #[test]
    fn same_key_same_pointer_and_bytes_counted_once() {
        static I: Interner = Interner::new("test", usize::MAX);
        let k = key(&[b"a"]);
        let a = I.get_or_build::<()>(k, |l| Ok(shape(l, "a"))).ok().unwrap();
        let used = I.used();
        assert!(used > 0);
        let b = I
            .get_or_build::<()>(k, |_| panic!("built twice"))
            .ok()
            .unwrap();
        assert!(std::ptr::eq(a, b));
        assert_eq!(I.used(), used);
    }

    #[test]
    fn full_refuses_new_shapes_and_serves_known_ones() {
        static I: Interner = Interner::new("test", usize::MAX);
        let known = I
            .get_or_build::<()>(key(&[b"k"]), |l| Ok(shape(l, "k")))
            .ok()
            .unwrap();
        I.set_cap(I.used());
        let again = I
            .get_or_build::<()>(key(&[b"k"]), |_| panic!("built twice"))
            .ok()
            .unwrap();
        assert!(std::ptr::eq(known, again));
        let used = I.used();
        let new = I.get_or_build::<()>(key(&[b"n"]), |l| Ok(shape(l, "n")));
        assert!(matches!(
            new,
            Err(InternError::Full(Full { label: "test", .. }))
        ));
        assert_eq!(I.used(), used, "a refused shape leaks nothing");
    }

    #[test]
    fn key_parts_are_delimited() {
        assert_ne!(key(&[b"ab", b"c"]), key(&[b"a", b"bc"]));
    }
}
