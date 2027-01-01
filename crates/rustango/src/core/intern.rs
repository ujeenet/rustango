//! Schemas built at runtime and leaked as `&'static`, shared by content.
//!
//! Each consumer owns one [`Interner`] with its own byte budget, so one
//! cannot starve another. A full interner still serves known shapes.

use std::collections::HashMap;
use std::mem;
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
    cache: OnceLock<Mutex<Shapes>>,
}

#[derive(Default)]
struct Shapes {
    known: HashMap<[u8; 32], &'static ModelSchema>,
    /// Bytes each owner's new shapes took.
    by_owner: HashMap<String, usize>,
}

/// A new shape would pass the interner's byte cap, or its owner's share.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the `{label}` schema interner is full ({cap} bytes)")]
pub(crate) struct Full {
    pub(crate) label: &'static str,
    pub(crate) cap: usize,
    /// What the owner has, when only its share is spent.
    pub(crate) share: Option<usize>,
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
        self.bytes += mem::size_of::<T>() * v.len();
        Box::leak(v.into_boxed_slice())
    }

    pub(crate) fn fields(&mut self, v: Vec<FieldSchema>) -> &'static [FieldSchema] {
        self.slice(v)
    }

    pub(crate) fn schema(&mut self, s: ModelSchema) -> &'static ModelSchema {
        self.bytes += mem::size_of::<ModelSchema>();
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

    fn shapes(&self) -> std::sync::MutexGuard<'_, Shapes> {
        let shapes = self.cache.get_or_init(Mutex::default);
        shapes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `owner` may leak `bytes` more. An owner never has more than is
    /// still free, so one alone fills half and leaves the others the rest.
    fn room(&self, shapes: &Shapes, owner: Option<&str>, bytes: usize) -> Result<(), Full> {
        let cap = self.cap.load(Ordering::Relaxed);
        let free = cap.saturating_sub(self.used());
        let full = |share| Full {
            label: self.label,
            cap,
            share,
        };
        if free < bytes.max(1) {
            return Err(full(None));
        }
        let has = owner.and_then(|o| shapes.by_owner.get(o).copied());
        match has.filter(|has| has.saturating_add(bytes) > free) {
            Some(has) => Err(full(Some(has))),
            None => Ok(()),
        }
    }

    /// [`Self::room`] before a build that may take `bytes`.
    #[cfg(feature = "_dynmodels")]
    pub(crate) fn has_room(&self, owner: Option<&str>, bytes: usize) -> Result<(), Full> {
        self.room(&self.shapes(), owner, bytes)
    }

    /// The schema under `key`, built once. Check and add run under one
    /// lock; a full interner refuses new keys before `build` runs.
    pub(crate) fn get_or_build<E>(
        &self,
        key: [u8; 32],
        build: impl FnOnce(&mut Leak) -> Result<ModelSchema, E>,
    ) -> Result<&'static ModelSchema, InternError<E>> {
        self.get_or_build_for(None, key, build)
    }

    /// [`Self::get_or_build`], where a new shape counts for `owner`.
    pub(crate) fn get_or_build_for<E>(
        &self,
        owner: Option<&str>,
        key: [u8; 32],
        build: impl FnOnce(&mut Leak) -> Result<ModelSchema, E>,
    ) -> Result<&'static ModelSchema, InternError<E>> {
        let mut shapes = self.shapes();
        if let Some(schema) = shapes.known.get(&key) {
            return Ok(schema);
        }
        self.room(&shapes, owner, 0).map_err(InternError::Full)?;
        let cap = self.cap.load(Ordering::Relaxed);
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
        if let Some(owner) = owner {
            *shapes.by_owner.entry(owner.to_owned()).or_default() += leak.bytes;
        }
        shapes.known.insert(key, schema);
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
    use std::ptr;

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
        assert!(ptr::eq(a, b));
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
        assert!(ptr::eq(known, again));
        let used = I.used();
        let new = I.get_or_build::<()>(key(&[b"n"]), |l| Ok(shape(l, "n")));
        assert!(matches!(
            new,
            Err(InternError::Full(Full { label: "test", .. }))
        ));
        assert_eq!(I.used(), used, "a refused shape leaks nothing");
    }

    /// One owner stops at half; another, a known shape and a shape of nobody
    /// go on.
    #[test]
    fn one_owner_leaves_room_for_the_others() {
        static I: Interner = Interner::new("test", 100_000);
        let add = |owner: &str, n: usize| {
            let k = key(&[owner.as_bytes(), &n.to_le_bytes()]);
            I.get_or_build_for::<()>(Some(owner), k, |l| Ok(shape(l, "t")))
        };
        let taken = (0..10_000).take_while(|n| add("heavy", *n).is_ok()).count();
        assert!(taken > 1, "{taken}");
        let Err(InternError::Full(full)) = add("heavy", taken) else {
            panic!("the heavy owner took all of it");
        };
        assert!(full.share.is_some_and(|b| b >= 45_000), "{full:?}");
        assert!(I.used() < 60_000, "{}", I.used());
        assert!(add("heavy", 0).is_ok(), "a known shape");
        assert!(add("light", 0).is_ok(), "another owner");
        assert!(I
            .get_or_build::<()>(key(&[b"x"]), |l| Ok(shape(l, "x")))
            .is_ok());
    }

    #[test]
    fn key_parts_are_delimited() {
        assert_ne!(key(&[b"ab", b"c"]), key(&[b"a", b"bc"]));
    }
}
