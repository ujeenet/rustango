//! Who may see and edit a table: one choice for each role of this admin.
//! Only the maker and superusers may, until someone chooses more.

use super::super::rights::{Change, Failed, Grants, Store, ACTIONS};
use super::*;

/// The choices of a role: the posted word, what the list shows.
pub(super) const CHOICES: [(&str, &str); 4] = [
    ("none", "No access"),
    ("view", "See the rows"),
    ("edit", "See, add and change rows"),
    ("all", "See, add, change and delete rows"),
];

/// Those for a view or a summary table: nobody writes its rows.
pub(super) const READ_CHOICES: [(&str, &str); 2] = [CHOICES[0], CHOICES[1]];

/// The rights a choice stands for; `None` for a word that changes nothing.
fn actions(choice: &str) -> Option<&'static [&'static str]> {
    match choice {
        "none" => Some(&[]),
        "view" => Some(&["view"]),
        "edit" => Some(&["view", "add", "change"]),
        "all" => Some(&ACTIONS),
        _ => None,
    }
}

/// One role, and what it may do with a table.
struct Role {
    id: i64,
    name: String,
    /// The user is in it, so the choice is a superuser's.
    mine: bool,
    held: Vec<String>,
}

impl Role {
    fn has(&self, action: &str) -> bool {
        self.held.iter().any(|a| a == action)
    }

    /// The choice that gives what the role has now; `keep` for another mix.
    fn choice(&self) -> &'static str {
        let same = |choice: &&str| {
            let of = actions(choice).unwrap_or_default();
            ACTIONS.iter().all(|a| self.has(a) == of.contains(a))
        };
        let mut all = CHOICES.iter().map(|(word, _)| *word);
        all.find(|c| same(c)).unwrap_or("keep")
    }

    fn json(&self, choice: &str) -> Value {
        json!({
            "id": self.id, "name": self.name, "mine": self.mine, "choice": choice,
            "held": self.held,
        })
    }
}

/// The roles' tables; `None` for an admin without roles, or an app that
/// keeps its own.
pub(super) fn store_of(page: &Page) -> Option<Store> {
    let store = Store::of(&page.ctx, page.who.as_ref());
    #[cfg(feature = "tenancy")]
    if matches!(store, Some(Store::Tenant)) && rustango::__dynmodels::app_keeps_rights() {
        return None;
    }
    store
}

/// Runs `$body` with the four models of `$store`.
#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
macro_rules! with_models {
    ($store:expr, |$role:ident, $right:ident, $member:ident| $body:expr) => {
        match $store {
            #[cfg(feature = "tenancy")]
            Store::Tenant => {
                use rustango::auth::permissions::{
                    Role as $role, RolePermission as $right, UserRole as $member,
                };
                $body
            }
            #[cfg(feature = "admin-staff")]
            Store::Staff => {
                use rustango::admin::staff::{
                    AdminRole as $role, AdminRolePermission as $right, AdminUserRole as $member,
                };
                $body
            }
        }
    };
}

/// The most roles a page lists.
#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
const ROLES: i64 = 200;

/// Which roles to read.
#[cfg_attr(
    not(any(feature = "tenancy", feature = "admin-staff")),
    allow(dead_code)
)]
enum Which {
    /// This page of them, by name; the first is 1.
    Page(i64),
    /// Those of a form.
    Ids(Vec<i64>),
}

/// Some roles, and how many there are.
struct Roles {
    some: Vec<Role>,
    /// The first one's place, from 1.
    from: i64,
    page: i64,
    pages: i64,
    total: i64,
}

/// The roles `which` names, with their rights on `table`; `None` for a table
/// not made yet.
#[cfg_attr(
    not(any(feature = "tenancy", feature = "admin-staff")),
    allow(unused_variables, clippy::unused_async)
)]
async fn roles(
    page: &Page,
    store: Store,
    table: Option<&str>,
    which: Which,
) -> Result<Roles, DynModelError> {
    #[cfg(any(feature = "tenancy", feature = "admin-staff"))]
    {
        use rustango::core::{Column as _, Op, SqlValue};
        use rustango::sql::{CounterPool as _, FetcherPool as _};
        let pool = page.pool();
        let user = page.who.as_ref().filter(|w| !w.is_superuser);
        let user = user.and_then(|w| w.user_id);
        with_models!(store, |Role_, Right, Member| {
            let all = Role_::objects().order_by(&[("name", false), ("id", false)]);
            let (all, at, pages, total) = match which {
                Which::Page(at) => {
                    let total = Role_::objects().count(pool).await?;
                    let pages = ((total + ROLES - 1) / ROLES).max(1);
                    let at = at.clamp(1, pages);
                    let all = all.limit(ROLES).offset((at - 1) * ROLES);
                    (all, at, pages, total)
                }
                Which::Ids(ids) => {
                    let total = ids.len() as i64;
                    let ids = ids.into_iter().map(SqlValue::from).collect();
                    (
                        all.filter_op("id", Op::In, SqlValue::List(ids)),
                        1,
                        1,
                        total,
                    )
                }
            };
            let all = all.fetch(pool).await?;
            let mut held = Vec::new();
            if let Some(table) = table {
                let of = Right::codename.istartswith(format!("{table}."));
                held = Right::objects().where_(of).fetch(pool).await?;
            }
            let mut mine = Vec::new();
            // The maker of a new table shares it with a role of theirs too.
            if let Some(user) = user.filter(|_| table.is_some()) {
                mine = Member::objects()
                    .filter("user_id", user)
                    .fetch(pool)
                    .await?;
            }
            let of = |id: i64| {
                let own = held.iter().filter(move |r| r.role_id == id);
                own.filter_map(|r| Some(r.codename.split_once('.')?.1.to_owned()))
            };
            let one = |r: Role_| {
                let id = *r.id.get()?;
                Some(Role {
                    id,
                    mine: mine.iter().any(|m| m.role_id == id),
                    held: of(id).collect(),
                    name: r.name,
                })
            };
            Ok(Roles {
                some: all.into_iter().filter_map(one).collect(),
                from: (at - 1) * ROLES + 1,
                page: at,
                pages,
                total,
            })
        })
    }
    #[cfg(not(any(feature = "tenancy", feature = "admin-staff")))]
    match store {}
}

/// What was chosen for the role `id` in the posted form.
fn posted(form: &[(String, String)], id: i64) -> Option<&str> {
    let field = format!("role_{id}");
    let found = form.iter().find(|(k, _)| *k == field);
    found.map(|(_, v)| v.as_str())
}

/// The roles a form has a choice for.
fn ids_in(form: &[(String, String)]) -> Vec<i64> {
    let id = |(k, _): &(String, String)| k.strip_prefix("role_")?.parse().ok();
    form.iter().filter_map(id).collect()
}

/// The page of roles the URL asks for.
fn page_asked(page: &Page) -> i64 {
    page.query("roles").parse().unwrap_or(1)
}

/// The roles for a page; null when there are none to choose here. `at` is the
/// table's own page, which turns through all of them.
async fn shown(page: &Page, at: Option<(&str, String)>, form: &[(String, String)]) -> Value {
    let Some(store) = store_of(page) else {
        return Value::Null;
    };
    let (table, url) = at.unzip();
    let which = Which::Page(if table.is_some() { page_asked(page) } else { 1 });
    match roles(page, store, table, which).await {
        Ok(r) => {
            let one = |r: &Role| r.json(posted(form, r.id).unwrap_or_else(|| r.choice()));
            let turn = |to: i64| {
                let url = url.as_ref().filter(|_| (1..=r.pages).contains(&to))?;
                Some(format!("{url}?roles={to}#sharing"))
            };
            json!({
                "roles": r.some.iter().map(one).collect::<Vec<_>>(),
                "from": r.from, "to": r.from - 1 + r.some.len() as i64, "total": r.total,
                "page": r.page, "cut": r.pages > 1, "new": table.is_none(),
                "before": turn(r.page - 1), "after": turn(r.page + 1),
            })
        }
        Err(e) => {
            tracing::error!(target: "rustango::dynmodels", error = %e, "roles of a table");
            Value::Null
        }
    }
}

/// The part of a form that makes a table.
pub(super) async fn for_new(page: &Page) -> Value {
    shown(page, None, &page.posted).await
}

/// The part of the page of `t`.
pub(super) async fn of(page: &Page, t: &DynTable) -> Value {
    shown(page, Some((&t.name, page.url_of(t, ""))), &[]).await
}

/// Give the maker of `table`, made by this request, its rights, and the roles
/// of the posted form theirs: all of them or none.
///
/// # Errors
/// Why none were given.
pub(super) async fn share_new(page: &Page, table: &str) -> Result<(), String> {
    write(page, table, true).await.map_err(|(_, why)| why)
}

/// Save the choices of the table's own page.
pub(super) async fn save(page: Page) -> Answer {
    let t = page.object().await?;
    let saved = write(&page, &t.row.name, false).await;
    saved.map_err(|(status, why)| alert(&page.ctx, status, &why))?;
    let to = match page_asked(&page) {
        1 => "?_notice=saved".to_owned(),
        at => format!("?_notice=saved&roles={at}"),
    };
    Ok(Redirect::to(&page.url_of(&t.row, &to)).into_response())
}

async fn write(page: &Page, table: &str, made: bool) -> Result<(), Wrong> {
    let failed = |why: String| {
        tracing::error!(target: "rustango::dynmodels", table, why, "rights on a table");
        let why = "The rights could not be saved, so none was changed. The log has the reason.";
        (StatusCode::INTERNAL_SERVER_ERROR, why.to_owned())
    };
    let ids = ids_in(&page.posted);
    let store = store_of(page);
    let some = match store.filter(|_| !ids.is_empty()) {
        Some(store) => {
            let read = roles(page, store, (!made).then_some(table), Which::Ids(ids)).await;
            read.map_err(|e| failed(e.to_string()))?.some
        }
        None => Vec::new(),
    };
    let mut changes = Vec::new();
    for role in some {
        let Some(want) = posted(&page.posted, role.id).and_then(actions) else {
            continue;
        };
        for action in ACTIONS {
            let give = want.contains(&action);
            if role.has(action) == give {
                continue;
            }
            #[cfg(feature = "admin-staff")]
            if !made && matches!(store, Some(Store::Staff)) {
                // The rule of the permission pages, as a tenant's are judged.
                if role.mine || !page.ctx.holds(table, action) {
                    return Err((StatusCode::FORBIDDEN, rights::SUPERUSER.to_owned()));
                }
            }
            let codename = format!("{table}.{action}");
            changes.push(Change {
                role: role.id,
                codename,
                give,
            });
        }
    }
    let Some(store) =
        Store::of(&page.ctx, page.who.as_ref()).filter(|_| made || !changes.is_empty())
    else {
        return Ok(());
    };
    let grants = Grants {
        table: table.to_owned(),
        who: page.who.clone(),
        made,
        roles: changes,
    };
    grants.save(store, page.pool()).await.map_err(|e| match e {
        Failed::Refused(why) => (StatusCode::FORBIDDEN, why),
        Failed::Broke(why) => failed(why),
    })
}
