//! The rows a delete takes or sets through the links of runtime tables. The
//! registry does not know those links, so they are read from the database and
//! said to the delete by a scope around it.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use super::Pinned;
use crate::core::{ModelEntry, ModelSchema};
use crate::migrate::v2::catalog::{self, DeleteLink};
use crate::orm::audit::cascade::{Child, Edge, RuntimeLinks, RUNTIME_LINKS};
use crate::sql::{schema_alias, ExecError, Pool, SqlExecutor};

/// Every link of one database that a delete follows.
pub struct LiveLinks(Vec<DeleteLink>);

impl LiveLinks {
    /// Those a delete of `table` rows can follow, over several links too.
    #[must_use]
    pub fn below(self, table: &str) -> Below {
        let mut links = Vec::new();
        let mut seen = HashSet::new();
        let mut next = vec![table.to_owned()];
        while let Some(parent) = next.pop() {
            if !seen.insert(parent.clone()) {
                continue;
            }
            for link in self.0.iter().filter(|l| l.parent == parent) {
                if !link.sets {
                    next.push(link.child.clone());
                }
                links.push(link.clone());
            }
        }
        Below(links)
    }
}

/// The links below one table.
pub struct Below(Vec<DeleteLink>);

impl Below {
    /// The tables they lead to that no model registers.
    #[must_use]
    pub fn tables(&self) -> Vec<&str> {
        let registered = ModelEntry::owners();
        let mut out: Vec<&str> = Vec::new();
        for table in self.0.iter().map(|l| l.child.as_str()) {
            if !registered.contains_key(table) && !out.contains(&table) {
                out.push(table);
            }
        }
        out
    }

    /// The links, with the model `model_of` gives for each of
    /// [`Self::tables`] and for `parent`. Names that last come from `leak`.
    ///
    /// # Errors
    /// Those of `model_of` and `leak`.
    pub fn with_models<X>(
        self,
        mut model_of: impl FnMut(&str) -> Result<&'static ModelSchema, X>,
        mut leak: impl FnMut(&str) -> Result<&'static str, X>,
    ) -> Result<RowLinks, X> {
        let registered = ModelEntry::owners();
        let mut edges = Vec::with_capacity(self.0.len());
        for link in self.0 {
            let child = match registered.get(link.child.as_str()) {
                Some(entry) => Child::Model(entry),
                None => Child::Runtime(model_of(&link.child)?),
            };
            let edge = Edge {
                child,
                fk_column: leak(&link.column)?,
                on: leak(&link.key)?,
                sets: link.sets,
            };
            edges.push((leak(&link.parent)?, edge));
        }
        Ok(RowLinks(Arc::new(RuntimeLinks::new(edges))))
    }
}

/// What a delete follows besides the links of registered models.
#[derive(Clone)]
pub struct RowLinks(Arc<RuntimeLinks>);

impl RowLinks {
    /// Run `f`, whose deletes follow these links: they check the rights on the
    /// tables they reach, and write the audit entries of the rows there.
    pub async fn scope<F: Future>(self, f: F) -> F::Output {
        RUNTIME_LINKS.scope(self.0, f).await
    }
}

/// The schema alias `model` is read by; `None` for a table of the tenant.
#[must_use]
pub fn alias_of(model: &'static ModelSchema) -> Option<&'static str> {
    model.table_schema.filter(|n| *n != schema_alias::mark())
}

/// Why the links were not found.
#[derive(Debug)]
#[non_exhaustive]
pub enum LinksError {
    Database(ExecError),
    /// For the log only.
    Logged(String),
}

/// Finds the links below one runtime table, now.
pub trait FindLinks: Send + Sync {
    fn links<'a>(
        &'a self,
        pool: &'a Pool,
    ) -> Pin<Box<dyn Future<Output = Result<RowLinks, String>> + Send + 'a>>;

    /// [`Self::links`], with the database's own error. Provided, so an add-on
    /// released before this patch still builds.
    fn links_or_why<'a>(
        &'a self,
        pool: &'a Pool,
    ) -> Pin<Box<dyn Future<Output = Result<RowLinks, LinksError>> + Send + 'a>> {
        Box::pin(async move { self.links(pool).await.map_err(LinksError::Logged) })
    }
}

impl<'c, E: SqlExecutor<'c>> Pinned<E> {
    /// The links in the database or schema of `model`, in one query.
    ///
    /// # Errors
    /// [`ExecError`].
    pub async fn links(self, model: &'static ModelSchema) -> Result<LiveLinks, ExecError> {
        let schema = match alias_of(model) {
            None => self.schema.as_deref().map(str::to_owned),
            Some(alias) => {
                let names = self.exec.schema_names();
                let names = names.unwrap_or_else(schema_alias::current_names);
                Some(names.physical(alias)?.to_owned())
            }
        };
        let links = catalog::delete_links(self.exec, schema.as_deref()).await?;
        Ok(LiveLinks(links))
    }
}
