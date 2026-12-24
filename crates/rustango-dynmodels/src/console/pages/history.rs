//! The card "History" of a table: the changes of its shape, and of who may
//! see and edit it. The second part is read from the audit log.

use chrono::{DateTime, Utc};

use super::super::words::step_text;
use super::*;
use crate::{DynChange, DynColumn};

/// The most entries the card shows.
const HISTORY: i64 = 20;

/// One entry of the card.
struct Entry {
    at: DateTime<Utc>,
    who: String,
    said: Vec<String>,
}

/// A name of the table, and when it had it.
#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
struct Named {
    name: String,
    since: DateTime<Utc>,
    until: Option<DateTime<Utc>>,
}

/// The card of `row`, the newest entry first.
pub(super) async fn of(page: &Page, row: &DynTable) -> Vec<Value> {
    let changes = changes(page, &row.name).await.unwrap_or_default();
    let mut all: Vec<Entry> = changes.iter().map(entry).collect();
    #[cfg(any(feature = "tenancy", feature = "admin-staff"))]
    all.extend(rights_given(page, &named(&row.name, &changes)).await);
    // Stable: what is of one moment stays in its order.
    all.sort_by(|a, b| b.at.cmp(&a.at));
    all.truncate(HISTORY as usize);
    let one = |e: Entry| {
        let at = e.at.format("%Y-%m-%d %H:%M UTC").to_string();
        json!({ "who": e.who, "at": at, "said": e.said })
    };
    all.into_iter().map(one).collect()
}

/// The names `changes` tell of, back to the oldest of them.
#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
fn named(now: &str, changes: &[DynChange]) -> Vec<Named> {
    let Some(oldest) = changes.last() else {
        let since = DateTime::UNIX_EPOCH;
        let name = now.to_owned();
        return vec![Named {
            name,
            since,
            until: None,
        }];
    };
    let mut out = Vec::new();
    let (mut name, mut until) = (now.to_owned(), None);
    for c in changes {
        let was = c.before.as_ref().and_then(|s| s["table"].as_str());
        if let Some(was) = was.filter(|was| *was != name) {
            let name = std::mem::replace(&mut name, was.to_owned());
            let until = until.replace(c.at);
            out.push(Named {
                name,
                since: c.at,
                until,
            });
        }
    }
    out.push(Named {
        name,
        since: oldest.at,
        until,
    });
    out
}

/// The changes of the table `name`, the newest first, also under its older
/// names, back to when it was made.
async fn changes(page: &Page, name: &str) -> Result<Vec<DynChange>, DynModelError> {
    let mut out: Vec<DynChange> = Vec::new();
    let mut name = name.to_owned();
    let mut last = i64::MAX;
    'names: loop {
        for c in page.tables.history(&name, HISTORY).await? {
            let id = c.id.get().copied().unwrap_or_default();
            // Newer entries of an older name are another table's.
            if id >= last {
                continue;
            }
            last = id;
            let was = c.before.as_ref().map(|s| s["table"].as_str());
            let was = was.map(|n| n.unwrap_or_default().to_owned());
            out.push(c);
            match was {
                None => return Ok(out),
                _ if out.len() as i64 >= HISTORY => return Ok(out),
                Some(old) if old != name => {
                    name = old;
                    continue 'names;
                }
                Some(_) => {}
            }
        }
        return Ok(out);
    }
}

/// One entry in plain words; a secret column stays without a name.
fn entry(c: &DynChange) -> Entry {
    let specs = [&c.before, &c.after].map(|s| {
        let spec = s.clone().map(serde_json::from_value::<DynModelSpec>);
        spec.and_then(Result::ok)
    });
    let secret = |n: &DynIdent| {
        let mut specs = specs.iter().flatten();
        specs.any(|s| {
            let by = |h: &DynColumn| s.uses_of_column(h.name.as_str());
            let mut hidden = s.columns.iter().filter(|c| c.is_hidden());
            hidden.any(|h| {
                h.name == *n
                    || by(h)
                        .iter()
                        .any(|u| u.split(' ').nth(1) == Some(n.as_str()))
            })
        })
    };
    let say = |s: &DynStep| match s.names().into_iter().any(secret) {
        true => "Changed something about a hidden column".to_owned(),
        false => step_text(s),
    };
    let said: Vec<String> = steps_of(&c.steps).iter().map(say).collect();
    Entry {
        at: c.at,
        who: c.who.clone(),
        said,
    }
}

#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
use given::rights_given;

#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
mod given {
    use std::collections::HashMap;

    use rustango::core::funcs::json_path;
    use rustango::core::{Column as _, Expr, JsonAs, Op, SqlValue, WhereExpr, F};
    use rustango::orm::audit::AuditLog;
    use rustango::sql::FetcherPool as _;

    use super::super::super::rights::{Store, ACTIONS};
    use super::*;

    /// Rows of the audit log read for one card: a choice for a role is up to
    /// four of them.
    const ROWS: i64 = HISTORY * 4;

    /// Entries this close to each other are one save of a form.
    const ONE_SAVE: chrono::TimeDelta = chrono::TimeDelta::seconds(2);

    /// Who a right is for.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Whom {
        Role(i64),
        User(i64),
    }

    /// What happened to a right.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Did {
        Gave,
        /// Took a right away, or said no to one user.
        Took,
        /// A user's own yes or no is gone; the roles decide again.
        Cleared,
    }

    impl Did {
        fn say(self, whom: &str, actions: &[&'static str]) -> String {
            let word = |a: &&'static str| if *a == "view" { "see" } else { *a };
            let mut words: Vec<&str> = actions.iter().map(word).collect();
            let last = words.pop().unwrap_or_default();
            let words = match words.is_empty() {
                true => last.to_owned(),
                false => format!("{} and {last}", words.join(", ")),
            };
            match self {
                Self::Gave => format!("{whom} may now {words} rows"),
                Self::Took => format!("{whom} may no longer {words} rows"),
                Self::Cleared => format!("Only the roles of {whom} say if they may {words} rows"),
            }
        }
    }

    /// One row of the log.
    struct Told {
        at: DateTime<Utc>,
        by: String,
        whom: Whom,
        did: Did,
        action: &'static str,
    }

    /// The action of `codename`, a right on `table`.
    fn action_of(codename: &str, table: &str) -> Option<&'static str> {
        let action = codename.strip_prefix(table)?.strip_prefix('.')?;
        ACTIONS.into_iter().find(|a| *a == action)
    }

    /// The rows of the log about a right on one of `names`. `own` are the
    /// users' rights of today: an entry that turns one round has only its id.
    fn wanted(names: &[Named], roles: &str, users: &str, own: &[i64]) -> WhereExpr {
        let is = |column: &'static str, op, rhs: SqlValue| WhereExpr::ExprCompare {
            lhs: F(column).into(),
            op,
            rhs: Expr::Literal(rhs),
        };
        let table = |name: &str| is("entity_table", Op::Eq, name.into());
        let mut any = Vec::new();
        for n in names {
            let codename = |a: &str| WhereExpr::ExprCompare {
                lhs: json_path(F("changes"), &["codename"], JsonAs::Text),
                op: Op::Eq,
                rhs: Expr::Literal(format!("{}.{a}", n.name).into()),
            };
            let mut all = vec![
                WhereExpr::Or(ACTIONS.into_iter().map(codename).collect()),
                is("occurred_at", Op::Gte, n.since.into()),
            ];
            all.extend(n.until.map(|t| is("occurred_at", Op::Lt, t.into())));
            any.push(WhereExpr::And(all));
        }
        let mut all = vec![WhereExpr::And(vec![
            WhereExpr::Or(vec![table(roles), table(users)]),
            WhereExpr::Or(any),
        ])];
        for id in own {
            let since = names.last().map(|n| n.since).unwrap_or_default();
            all.push(WhereExpr::And(vec![
                table(users),
                is("entity_pk", Op::Eq, id.to_string().into()),
                is("operation", Op::Eq, AuditOp::Update.as_str().into()),
                is("occurred_at", Op::Gte, since.into()),
            ]));
        }
        WhereExpr::Or(all)
    }

    /// `$body` with the tables of `$store`: a role's rights, a user's own,
    /// the roles and the users.
    macro_rules! with_tables {
        ($store:expr, |$right:ident, $own:ident, $role:ident, $user:ident| $body:expr) => {
            match $store {
                #[cfg(feature = "tenancy")]
                Store::Tenant => {
                    use rustango::auth::permissions::{
                        Role as $role, RolePermission as $right, UserPermission as $own,
                    };
                    use rustango::auth::User as $user;
                    $body
                }
                #[cfg(feature = "admin-staff")]
                Store::Staff => {
                    use rustango::admin::staff::{
                        AdminRole as $role, AdminRolePermission as $right,
                        AdminUserPermission as $own,
                    };
                    use rustango::admin::AdminUser as $user;
                    $body
                }
            }
        };
    }

    /// The changes of the rights on a table that had these `names`.
    pub(super) async fn rights_given(page: &Page, names: &[Named]) -> Vec<Entry> {
        let Some(store) = sharing::store_of(page) else {
            return Vec::new();
        };
        read(store, names, page.pool()).await.unwrap_or_else(|e| {
            tracing::error!(target: "rustango::dynmodels", error = %e, "rights in a history");
            Vec::new()
        })
    }

    async fn read(store: Store, names: &[Named], pool: &Pool) -> Result<Vec<Entry>, DynModelError> {
        with_tables!(store, |Right, Own, Role, User| {
            let now = names.first().map_or("", |n| n.name.as_str());
            let own = Own::objects().where_(Own::codename.istartswith(format!("{now}.")));
            let own = own.limit(ROWS).fetch(pool).await?;
            let own: HashMap<i64, (i64, String)> = own
                .into_iter()
                .filter_map(|r| Some((*r.id.get()?, (r.user_id, r.codename))))
                .collect();
            let ids: Vec<i64> = own.keys().copied().collect();
            let (roles, users) = (Right::SCHEMA.table, Own::SCHEMA.table);
            let log = AuditLog::objects()
                .where_raw(wanted(names, roles, users, &ids))
                .order_by(&[("occurred_at", true), ("id", true)])
                .limit(ROWS);
            let told: Vec<Told> = log
                .fetch(pool)
                .await?
                .iter()
                .filter_map(|r| told(r, names, roles, &own))
                .collect();
            if told.is_empty() {
                return Ok(Vec::new());
            }
            let mut role_ids = Vec::new();
            let mut user_ids: Vec<i64> = told.iter().filter_map(|t| user_of(&t.by)).collect();
            for t in &told {
                match t.whom {
                    Whom::Role(id) => role_ids.push(id),
                    Whom::User(id) => user_ids.push(id),
                }
            }
            let list = |ids: Vec<i64>| SqlValue::List(ids.into_iter().map(Into::into).collect());
            let mut called: HashMap<(bool, i64), String> = HashMap::new();
            if !role_ids.is_empty() {
                let rows = Role::objects().filter_op("id", Op::In, list(role_ids));
                for r in rows.fetch(pool).await? {
                    called.extend(r.id.get().map(|id| ((true, *id), r.name.clone())));
                }
            }
            if !user_ids.is_empty() {
                let rows = User::objects().filter_op("id", Op::In, list(user_ids));
                for u in rows.fetch(pool).await? {
                    called.extend(u.id.get().map(|id| ((false, *id), u.username.clone())));
                }
            }
            Ok(entries(&told, &called))
        })
    }

    /// The user a source names.
    fn user_of(source: &str) -> Option<i64> {
        source.strip_prefix("user:")?.parse().ok()
    }

    /// What `r` tells; `None` for a right that only moved with the table's name.
    fn told(
        r: &AuditLog,
        names: &[Named],
        roles: &str,
        own: &HashMap<i64, (i64, String)>,
    ) -> Option<Told> {
        let is = |op: AuditOp| r.operation == op.as_str();
        let (whom, codename, did) = if is(AuditOp::Update) {
            let yes = r.changes["granted"]["after"].as_bool()?;
            let (user, codename) = own.get(&r.entity_pk.parse().ok()?)?;
            let did = if yes { Did::Gave } else { Did::Took };
            (Whom::User(*user), codename.as_str(), did)
        } else {
            let codename = r.changes["codename"].as_str()?;
            let made = is(AuditOp::Create);
            if r.entity_table == roles {
                let did = if made { Did::Gave } else { Did::Took };
                (Whom::Role(r.changes["role_id"].as_i64()?), codename, did)
            } else {
                let did = match (made, r.changes["granted"].as_bool()?) {
                    (false, _) => Did::Cleared,
                    (true, true) => Did::Gave,
                    (true, false) => Did::Took,
                };
                (Whom::User(r.changes["user_id"].as_i64()?), codename, did)
            }
        };
        Some(Told {
            at: r.occurred_at,
            by: r.source.clone(),
            whom,
            did,
            action: names.iter().find_map(|n| action_of(codename, &n.name))?,
        })
    }

    /// `told`, the newest first, with one entry for each save.
    fn entries(told: &[Told], called: &HashMap<(bool, i64), String>) -> Vec<Entry> {
        let name = |whom: Whom| {
            let (role, id) = match whom {
                Whom::Role(id) => (true, id),
                Whom::User(id) => (false, id),
            };
            let gone = || format!("{} {id}", if role { "Role" } else { "User" });
            called.get(&(role, id)).cloned().unwrap_or_else(gone)
        };
        let mut saves: Vec<Vec<&Told>> = Vec::new();
        for t in told {
            let same = |save: &&mut Vec<&Told>| {
                let last = save[save.len() - 1];
                let twice = save
                    .iter()
                    .any(|o| o.whom == t.whom && o.action == t.action);
                last.by == t.by && last.at - t.at <= ONE_SAVE && !twice
            };
            match saves.last_mut().filter(same) {
                Some(save) => save.push(t),
                None => saves.push(vec![t]),
            }
        }
        let mut out = Vec::new();
        for save in saves {
            let mut said: Vec<(Whom, Did)> = Vec::new();
            for t in save.iter().rev() {
                if !said.contains(&(t.whom, t.did)) {
                    said.push((t.whom, t.did));
                }
            }
            let say = |(whom, did): (Whom, Did)| {
                let of = |a: &&str| {
                    let mut all = save.iter();
                    all.any(|t| t.whom == whom && t.did == did && t.action == *a)
                };
                let actions: Vec<&str> = ACTIONS.into_iter().filter(of).collect();
                did.say(&name(whom), &actions)
            };
            let by = &save[0].by;
            out.push(Entry {
                at: save[0].at,
                who: user_of(by).map_or_else(|| by.clone(), |id| name(Whom::User(id))),
                said: said.into_iter().map(say).collect(),
            });
        }
        out
    }
}
