//! Which columns a serializer guards with `requires_perm`, so a ViewSet with
//! one serializer per action cannot guard a column in one and not in another.

#[cfg(any(feature = "admin", feature = "tenancy"))]
use std::collections::{BTreeMap, BTreeSet};

use super::ModelSerializer;
use std::any;

/// One field's column and codename. Not public API.
#[derive(Clone, Debug)]
#[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
struct FieldGuard {
    model: &'static str,
    column: String,
    codename: Option<&'static str>,
    shown: bool,
    written: bool,
}

/// The fields of a serializer and of those nested in it. The derive fills
/// it through [`ModelSerializer::field_guards`]. Not public API.
#[doc(hidden)]
#[derive(Clone, Debug, Default)]
pub struct FieldGuards {
    fields: Vec<FieldGuard>,
    /// The model the fields being added belong to.
    model: &'static str,
    /// Serializers already walked: one may nest itself.
    seen: Vec<&'static str>,
}

/// Every `(model, column)` and the codenames it needs; none when open.
#[cfg(any(feature = "admin", feature = "tenancy"))]
type Guarded = BTreeMap<(&'static str, String), BTreeSet<&'static str>>;

impl FieldGuards {
    /// A field over model field `column`.
    pub fn field(
        &mut self,
        column: &str,
        codename: Option<&'static str>,
        (shown, written): (bool, bool),
    ) {
        self.fields.push(FieldGuard {
            model: self.model,
            column: column.to_owned(),
            codename,
            shown,
            written,
        });
    }

    /// The fields of `S`, nested in a shown field.
    pub fn child<S: ModelSerializer>(&mut self) {
        let name = any::type_name::<S>();
        if self.seen.contains(&name) {
            return;
        }
        self.seen.push(name);
        let parent = std::mem::replace(&mut self.model, any::type_name::<S::Model>());
        S::field_guards(self);
        self.model = parent;
    }

    /// The fields of `S` and of every serializer nested in it.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub(crate) fn of<S: ModelSerializer>() -> Self {
        let mut out = Self::default();
        out.child::<S>();
        out
    }

    /// What the shown (or else the written) fields need. A column one field
    /// shows openly is open, whatever guards another field over it.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub(crate) fn guarded(&self, shown: bool) -> Guarded {
        let mut open = BTreeSet::new();
        let mut out = Guarded::new();
        // A create or update serializer is not rendered: its nested ones do nothing.
        let used = |f: &&FieldGuard| if shown { f.shown } else { f.written };
        for f in self.fields.iter().filter(used) {
            let key = (f.model, f.column.clone());
            let needs = out.entry(key.clone()).or_default();
            match f.codename {
                Some(c) => {
                    needs.insert(c);
                }
                None => {
                    open.insert(key);
                }
            }
        }
        for key in open {
            out.insert(key, BTreeSet::new());
        }
        out
    }
}
