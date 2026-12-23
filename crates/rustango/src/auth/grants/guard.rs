//! The anti-escalation rule for every holder kind's grant tables: a
//! non-superuser grants only what they hold and never changes their own grants.

use std::collections::BTreeSet;

use super::{Effective, Holder, HolderKind};
use crate::core::{Filter, Op, SelectQuery, SqlValue, UserId, WhereExpr};

/// A role the framework may look up by name: only a managed one.
pub(crate) trait NamedRole {
    fn role_name(&self) -> &str;
    fn is_managed(&self) -> bool;
}

/// Of `rows`, the roles named exactly `names` (the database may fold case);
/// refused when one is not managed, so a role a user made never stands in.
pub(crate) fn only_managed<R: NamedRole>(
    rows: Vec<R>,
    names: &[String],
) -> Result<Vec<R>, GrantRefusal> {
    let named: Vec<R> = rows
        .into_iter()
        .filter(|r| names.iter().any(|n| n == r.role_name()))
        .collect();
    match named.iter().find(|r| !r.is_managed()) {
        Some(r) => Err(GrantRefusal::Unmanaged {
            name: r.role_name().to_owned(),
        }),
        None => Ok(named),
    }
}

/// Why a role or grant change was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum GrantRefusal {
    /// The grantor does not hold this codename.
    #[error("you can only grant or revoke permissions you hold; you do not hold `{codename}`")]
    NotHeld {
        /// The codename the grantor lacks.
        codename: String,
    },
    /// The change is to the grantor's own roles or permissions.
    #[error("you cannot change your own roles or permissions")]
    OwnGrants,
    /// No user stands behind the change, so the rule cannot judge it.
    #[error("only a superuser can change roles or permissions here")]
    Unidentified,
    /// The change renames, deletes, or sets or clears `managed` on a managed role.
    #[error("only a superuser can rename, delete or change the managed role `{name}`")]
    Managed {
        /// The role's name.
        name: String,
    },
    /// A seed or SSO role map looked up a role by name, and the role with
    /// that name is not managed: it is not used in the framework's stead.
    #[error(
        "the role `{name}` is not managed, so it is not used by name; a superuser can mark it managed"
    )]
    Unmanaged {
        /// The role's name.
        name: String,
    },
    /// The framework grant tables are not used: an app permission source
    /// replaces them (`GrantSource::replace`).
    #[error("grants come from the app's permission source; change them there")]
    ManagedElsewhere,
    /// No model or view this admin serves has this codename.
    #[error("`{codename}` is not a permission this admin knows")]
    UnknownCodename {
        /// The codename written.
        codename: String,
    },
    /// A name is longer than its column holds; nothing was written.
    #[error("`{model}.{field}` takes at most {max} characters, got {actual}")]
    TooLong {
        /// The model, e.g. `RolePermission`.
        model: &'static str,
        /// The field, e.g. `codename`.
        field: &'static str,
        /// The column's `max_length`.
        max: u32,
        /// The length given, in characters.
        actual: u32,
    },
}

/// Who makes a grant change: trusted, or a holder the rule judges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum By {
    /// App code, a migration, the CLI, SSO role sync or an acting superuser.
    System,
    /// A signed-in user, judged against their own grants.
    User(Holder),
}

/// A grantor and what an app source that joins the framework tables grants
/// it, read on the pool before the write's transaction opens: in the
/// transaction only the tables can be read.
#[derive(Debug, Clone)]
pub(crate) struct Acting {
    by: By,
    source: Vec<String>,
}

impl Acting {
    /// `by`, with its source codenames read on `pool`; no read unless a
    /// source joins the tables.
    ///
    /// # Errors
    /// The read, so a failing source refuses the write.
    pub(crate) async fn read(by: By, pool: &crate::sql::Pool) -> Result<Self, super::ReadError> {
        let source = match by {
            By::User(holder) => Effective::source_codenames(holder, pool).await?,
            By::System => Vec::new(),
        };
        Ok(Self { by, source })
    }

    /// `by` judged by the framework tables alone, where no pool is at hand:
    /// never more than it holds.
    pub(crate) fn tables_only(by: By) -> Self {
        Self {
            by,
            source: Vec::new(),
        }
    }
}

/// A role row of the grant tables: of the kind the change is judged for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GrantRole(i64);

impl GrantRole {
    const fn get(self) -> i64 {
        self.0
    }
}

#[cfg(feature = "tenancy")]
impl From<crate::auth::permissions::RoleId> for GrantRole {
    fn from(id: crate::auth::permissions::RoleId) -> Self {
        Self(id.get())
    }
}

/// One change to who holds what, as the rule judges it.
#[derive(Debug, Clone)]
pub(crate) enum GrantChange {
    /// A codename granted to or revoked from a role.
    RolePerm { role: GrantRole, codename: String },
    /// A user added to or removed from a role.
    Membership { user: UserId, role: GrantRole },
    /// A user's own grant or denial of a codename.
    UserPerm { user: UserId, codename: String },
    /// A role deleted or renamed, as it stood before the write: either
    /// moves its codenames off its members or onto whoever its name means.
    WholeRole {
        codenames: Vec<String>,
        members: Vec<UserId>,
    },
    /// A managed role renamed or deleted, or `managed` set or cleared.
    ManagedRole { name: String },
}

/// A grant check that did not pass: refused, or its reads failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum GrantCheckError {
    #[error(transparent)]
    Refused(#[from] GrantRefusal),
    #[error(transparent)]
    Exec(#[from] crate::sql::ExecError),
}

/// The rule, the one check every grant write goes through: the helpers and
/// the admin. `kind` owns the tables changed. Reads the tables in `tx`, so it
/// sees the write, with the source codenames `acting` carries.
///
/// # Errors
/// [`GrantCheckError::Refused`], or a driver error.
pub(crate) async fn check_grants(
    tx: &mut crate::sql::PoolTx<'_>,
    acting: &Acting,
    kind: HolderKind,
    changes: &[GrantChange],
) -> Result<(), GrantCheckError> {
    if super::replaced(kind) {
        return Err(GrantRefusal::ManagedElsewhere.into());
    }
    let By::User(holder) = acting.by else {
        return Ok(());
    };
    if changes.is_empty() {
        return Ok(());
    }
    // A user of one table never changes another table's grants.
    if holder.kind() != kind {
        return Err(GrantRefusal::Unidentified.into());
    }
    let held = Effective::read_tables(holder, &mut *tx, acting.source.clone()).await?;
    if held.is_superuser() {
        return Ok(());
    }
    let uid = holder.id();
    for change in changes {
        let (own, needed) = match change {
            GrantChange::ManagedRole { name } => {
                return Err(GrantRefusal::Managed { name: name.clone() }.into());
            }
            GrantChange::RolePerm { role, codename } => (
                is_member(tx, kind, uid, *role).await?,
                vec![codename.clone()],
            ),
            GrantChange::Membership { user, role } => {
                (*user == uid, role_codenames(tx, kind, &[*role]).await?)
            }
            GrantChange::UserPerm { user, codename } => (*user == uid, vec![codename.clone()]),
            GrantChange::WholeRole { codenames, members } => {
                (members.contains(&uid), codenames.clone())
            }
        };
        if own {
            return Err(GrantRefusal::OwnGrants.into());
        }
        if let Some(codename) = needed.into_iter().find(|c| !held.has(c)) {
            return Err(GrantRefusal::NotHeld { codename }.into());
        }
    }
    Ok(())
}

/// The rows of `model` matching every `(column, value)`.
async fn rows_where(
    tx: &mut crate::sql::PoolTx<'_>,
    model: &'static crate::core::ModelSchema,
    filters: Vec<Filter>,
) -> Result<Vec<serde_json::Value>, crate::sql::ExecError> {
    let fields: Vec<_> = model.scalar_fields().collect();
    let q = SelectQuery {
        where_clause: WhereExpr::and_predicates(filters),
        ..SelectQuery::new(model)
    };
    crate::sql::select_rows_as_json_tx(tx, &q, &fields).await
}

async fn is_member(
    tx: &mut crate::sql::PoolTx<'_>,
    kind: HolderKind,
    user: UserId,
    role: GrantRole,
) -> Result<bool, crate::sql::ExecError> {
    let rows = rows_where(
        tx,
        kind.tables().user_roles(),
        vec![
            Filter::new("user_id", Op::Eq, user.get()),
            Filter::new("role_id", Op::Eq, role.get()),
        ],
    )
    .await?;
    Ok(!rows.is_empty())
}

/// `(role_id, codename)` of the given roles.
async fn role_perm_pairs(
    tx: &mut crate::sql::PoolTx<'_>,
    kind: HolderKind,
    roles: &[GrantRole],
) -> Result<Vec<(GrantRole, String)>, crate::sql::ExecError> {
    let ids = roles.iter().map(|r| SqlValue::I64(r.get())).collect();
    let rows = rows_where(
        tx,
        kind.tables().role_perms(),
        vec![Filter::new("role_id", Op::In, SqlValue::List(ids))],
    )
    .await?;
    Ok(rows
        .iter()
        .filter_map(|r| Some((role(r, "role_id")?, text(r, "codename")?)))
        .collect())
}

async fn role_codenames(
    tx: &mut crate::sql::PoolTx<'_>,
    kind: HolderKind,
    roles: &[GrantRole],
) -> Result<Vec<String>, crate::sql::ExecError> {
    let pairs = role_perm_pairs(tx, kind, roles).await?;
    Ok(pairs.into_iter().map(|(_, c)| c).collect())
}

fn int(row: &serde_json::Value, key: &str) -> Option<i64> {
    row.get(key).and_then(serde_json::Value::as_i64)
}

fn role(row: &serde_json::Value, key: &str) -> Option<GrantRole> {
    int(row, key).map(GrantRole)
}

fn text(row: &serde_json::Value, key: &str) -> Option<String> {
    row.get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// The anti-escalation rule for one admin write on a grant table, in its
/// transaction: [`Self::before`] reads the rows the write changes,
/// [`Self::check`] judges them with the rows it leaves.
pub(crate) struct AdminGrantWrite {
    /// `None` when the table holds no grants.
    target: Option<(HolderKind, &'static crate::core::ModelSchema)>,
    before: Vec<serde_json::Value>,
    /// Of the roles written: `(role, codename)` and `(role, member)`, read
    /// before an FK cascade can take them.
    role_perms: Vec<(GrantRole, String)>,
    members: Vec<(GrantRole, UserId)>,
    /// The codenames a write may name; `None` takes any.
    known: Option<BTreeSet<String>>,
}

impl AdminGrantWrite {
    /// The rows `pks` of `model` before the write, and a role's codenames
    /// and members; nothing off the grant tables. `known` lists the
    /// codenames an admin-staff grant may name, asked only for those tables.
    ///
    /// # Errors
    /// [`GrantRefusal::ManagedElsewhere`] under a replacing source, or a driver error.
    #[cfg_attr(not(feature = "admin-staff"), allow(unused_variables))]
    pub(crate) async fn before(
        tx: &mut crate::sql::PoolTx<'_>,
        model: &'static crate::core::ModelSchema,
        pks: &[SqlValue],
        known: &(dyn Fn() -> BTreeSet<String> + Sync),
    ) -> Result<Self, GrantCheckError> {
        let mut write = Self {
            target: None,
            before: Vec::new(),
            role_perms: Vec::new(),
            members: Vec::new(),
            known: None,
        };
        let Some(kind) = super::is_grant_table(model.table) else {
            return Ok(write);
        };
        if super::replaced(kind) {
            return Err(GrantRefusal::ManagedElsewhere.into());
        }
        write.target = Some((kind, model));
        #[cfg(feature = "admin-staff")]
        if kind == HolderKind::AdminUser {
            write.known = Some(known());
        }
        write.before = grant_rows(tx, model, pks).await?;
        if model.table == kind.tables().roles().table && !pks.is_empty() {
            let roles: Vec<GrantRole> = pks.iter().filter_map(pk_int).map(GrantRole).collect();
            write.role_perms = role_perm_pairs(tx, kind, &roles).await?;
            let ids = roles.iter().map(|r| SqlValue::I64(r.get())).collect();
            let rows = rows_where(
                tx,
                kind.tables().user_roles(),
                vec![Filter::new("role_id", Op::In, SqlValue::List(ids))],
            )
            .await?;
            write.members = rows
                .iter()
                .filter_map(|r| Some((role(r, "role_id")?, UserId::new(int(r, "user_id")?))))
                .collect();
        }
        Ok(write)
    }

    /// Judge the write: the rows it removed or changed, and `after_pks` as
    /// written. `acting` is `None` when no user stands behind the request.
    ///
    /// # Errors
    /// [`GrantCheckError::Refused`], or a driver error.
    pub(crate) async fn check(
        self,
        tx: &mut crate::sql::PoolTx<'_>,
        acting: Option<&Acting>,
        after_pks: &[SqlValue],
    ) -> Result<(), GrantCheckError> {
        let Some((kind, model)) = self.target else {
            return Ok(());
        };
        let after = grant_rows(tx, model, after_pks).await?;
        if let Some(known) = &self.known {
            let was: BTreeSet<String> = self
                .before
                .iter()
                .filter_map(|r| text(r, "codename"))
                .collect();
            let new = after.iter().filter_map(|r| text(r, "codename"));
            if let Some(codename) = new
                .filter(|c| !was.contains(c))
                .find(|c| !known.contains(c))
            {
                return Err(GrantRefusal::UnknownCodename { codename }.into());
            }
        }
        let changes = self.changes(kind, model, &after);
        match acting {
            Some(acting) => check_grants(tx, acting, kind, &changes).await,
            None if changes.is_empty() => Ok(()),
            None => Err(GrantRefusal::Unidentified.into()),
        }
    }

    /// What the write changes, as the rule judges it.
    fn changes(
        &self,
        kind: HolderKind,
        model: &crate::core::ModelSchema,
        after: &[serde_json::Value],
    ) -> Vec<GrantChange> {
        if model.table != kind.tables().roles().table {
            let rows = self.before.iter().chain(after);
            return rows
                .filter_map(|row| row_change(kind, model.table, row))
                .collect();
        }
        // A deleted role revokes its codenames from its members; a renamed
        // one hands them to whoever looks the role up by its new name.
        let name_of = |row: &serde_json::Value| text(row, "name").unwrap_or_default();
        let mut changes = Vec::new();
        for row in &self.before {
            let Some(id) = role(row, "id") else {
                continue;
            };
            let kept = after.iter().find(|a| role(a, "id") == Some(id));
            let renamed = kept.is_none_or(|a| a.get("name") != row.get("name"));
            // Seeds and SSO role maps find a managed role by its name.
            if managed(row) && (renamed || kept.is_some_and(|a| !managed(a))) {
                changes.push(GrantChange::ManagedRole { name: name_of(row) });
            }
            if renamed {
                changes.push(GrantChange::WholeRole {
                    codenames: (self.role_perms.iter())
                        .filter(|(r, _)| *r == id)
                        .map(|(_, c)| c.clone())
                        .collect(),
                    members: (self.members.iter())
                        .filter(|(r, _)| *r == id)
                        .map(|(_, u)| *u)
                        .collect(),
                });
            }
        }
        for row in after.iter().filter(|a| managed(a)) {
            let was = self.before.iter().find(|b| int(b, "id") == int(row, "id"));
            if !was.is_some_and(managed) {
                changes.push(GrantChange::ManagedRole { name: name_of(row) });
            }
        }
        changes
    }
}

fn pk_int(v: &SqlValue) -> Option<i64> {
    match v {
        SqlValue::I64(n) => Some(*n),
        SqlValue::I32(n) => Some(i64::from(*n)),
        SqlValue::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// A role row's `managed`, as a JSON bool or a 0/1 integer.
fn managed(row: &serde_json::Value) -> bool {
    match row.get("managed") {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(v) => v.as_i64().is_some_and(|n| n != 0),
        None => false,
    }
}

/// The rows `pks` of `model`, in one read.
async fn grant_rows(
    tx: &mut crate::sql::PoolTx<'_>,
    model: &'static crate::core::ModelSchema,
    pks: &[SqlValue],
) -> Result<Vec<serde_json::Value>, crate::sql::ExecError> {
    if pks.is_empty() {
        return Ok(Vec::new());
    }
    let fields: Vec<_> = model.scalar_fields().collect();
    let q = SelectQuery::by_pk_in(model, "id", pks.to_vec());
    crate::sql::select_rows_as_json_tx(tx, &q, &fields).await
}

/// The change one stored or written grant row stands for.
fn row_change(kind: HolderKind, table: &str, row: &serde_json::Value) -> Option<GrantChange> {
    let t = kind.tables();
    if table == t.role_perms().table {
        Some(GrantChange::RolePerm {
            role: role(row, "role_id")?,
            codename: text(row, "codename")?,
        })
    } else if table == t.user_roles().table {
        Some(GrantChange::Membership {
            user: UserId::new(int(row, "user_id")?),
            role: role(row, "role_id")?,
        })
    } else if table == t.user_perms().table {
        Some(GrantChange::UserPerm {
            user: UserId::new(int(row, "user_id")?),
            codename: text(row, "codename")?,
        })
    } else {
        None
    }
}
