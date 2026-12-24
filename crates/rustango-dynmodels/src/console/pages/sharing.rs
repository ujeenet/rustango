//! Who may see and edit a table: one choice for each role of this admin.
//! Only the maker and superusers may, until someone chooses more.

use super::super::rights::ACTIONS;
use super::*;

/// The choices of a role: the posted word, what the list shows.
pub(super) const CHOICES: [(&str, &str); 4] = [
    ("none", "No access"),
    ("view", "See the rows"),
    ("edit", "See, add and change rows"),
    ("all", "See, add, change and delete rows"),
];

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

/// Where the roles of this admin are.
#[derive(Clone, Copy)]
enum Store {
    #[cfg(feature = "tenancy")]
    Tenant,
    #[cfg(feature = "admin-staff")]
    Staff,
}

impl Store {
    /// `None` for an admin without roles, or an app that keeps its own.
    #[cfg_attr(
        not(any(feature = "tenancy", feature = "admin-staff")),
        allow(unused_variables)
    )]
    fn of(page: &Page) -> Option<Self> {
        #[cfg(feature = "tenancy")]
        if page.ctx.is_tenant_admin() {
            let own = rustango::__dynmodels::app_keeps_rights();
            return (!own).then_some(Self::Tenant);
        }
        #[cfg(feature = "admin-staff")]
        if page.who.is_some() {
            return Some(Self::Staff);
        }
        None
    }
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

/// Every role, with its rights on `table`; `None` for a table not made yet.
#[cfg_attr(
    not(any(feature = "tenancy", feature = "admin-staff")),
    allow(unused_variables, clippy::unused_async)
)]
async fn roles(page: &Page, store: Store, table: Option<&str>) -> Result<Vec<Role>, DynModelError> {
    #[cfg(any(feature = "tenancy", feature = "admin-staff"))]
    {
        use rustango::core::Column as _;
        use rustango::sql::FetcherPool as _;
        let pool = page.pool();
        let user = page.who.as_ref().filter(|w| !w.is_superuser);
        let user = user.and_then(|w| w.user_id);
        with_models!(store, |Role_, Right, Member| {
            let all = Role_::objects().order_by(&[("name", false)]).limit(ROLES);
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
            Ok(all
                .into_iter()
                .filter_map(|r| {
                    let id = *r.id.get()?;
                    Some(Role {
                        id,
                        mine: mine.iter().any(|m| m.role_id == id),
                        held: of(id).collect(),
                        name: r.name,
                    })
                })
                .collect())
        })
    }
    #[cfg(not(any(feature = "tenancy", feature = "admin-staff")))]
    match store {}
}

/// What was chosen for `role` in the posted form.
fn posted<'p>(form: &'p [(String, String)], role: &Role) -> Option<&'p str> {
    let field = format!("role_{}", role.id);
    let found = form.iter().find(|(k, _)| *k == field);
    found.map(|(_, v)| v.as_str())
}

/// The roles for a page; null when there are none to choose here.
async fn shown(page: &Page, table: Option<&str>, form: &[(String, String)]) -> Value {
    let Some(store) = Store::of(page) else {
        return Value::Null;
    };
    match roles(page, store, table).await {
        Ok(roles) => {
            let one = |r: &Role| r.json(posted(form, r).unwrap_or_else(|| r.choice()));
            json!({ "roles": roles.iter().map(one).collect::<Vec<_>>() })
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

/// The part of the page of `table`.
pub(super) async fn of(page: &Page, table: &str) -> Value {
    shown(page, Some(table), &[]).await
}

/// Give the roles of the posted form their rights on the `table` this request
/// made. The maker has all four and nobody else has any, so nothing is
/// passed on that is not theirs, not even to a role they are in.
///
/// # Errors
/// Why not all were given.
pub(super) async fn share_new(page: &Page, table: &str) -> Result<(), String> {
    write(page, table, true).await.map_err(|(_, why)| why)
}

/// Save the choices of the table's own page.
pub(super) async fn save(page: Page) -> Answer {
    let t = page.table().await?;
    let saved = write(&page, &t.row.name, false).await;
    saved.map_err(|(status, why)| alert(&page.ctx, status, &why))?;
    Ok(Redirect::to(&page.url_of(&t.row, "?_notice=saved")).into_response())
}

async fn write(page: &Page, table: &str, made_now: bool) -> Result<(), Wrong> {
    let Some(store) = Store::of(page) else {
        return Ok(());
    };
    let failed = |why: String| {
        tracing::error!(target: "rustango::dynmodels", table, why, "rights of a role");
        let why = "The rights could not be saved. The log has the reason.";
        (StatusCode::INTERNAL_SERVER_ERROR, why.to_owned())
    };
    let for_page = (!made_now).then_some(table);
    let roles = roles(page, store, for_page).await;
    for role in roles.map_err(|e| failed(e.to_string()))? {
        let Some(want) = posted(&page.posted, &role).and_then(actions) else {
            continue;
        };
        let differs = |a: &&&str| role.has(a) != want.contains(*a);
        for action in ACTIONS.iter().filter(differs) {
            let give = want.contains(action);
            let change = Change {
                role: &role,
                codename: format!("{table}.{action}"),
                give,
            };
            change
                .write(page, store, made_now)
                .await
                .map_err(|e| match e {
                    Failed::Refused(why) => (StatusCode::FORBIDDEN, why),
                    Failed::Broke(why) => failed(why),
                })?;
        }
    }
    Ok(())
}

/// One right given to a role, or taken.
#[cfg_attr(
    not(any(feature = "tenancy", feature = "admin-staff")),
    allow(dead_code)
)]
struct Change<'r> {
    role: &'r Role,
    codename: String,
    give: bool,
}

#[cfg_attr(
    not(any(feature = "tenancy", feature = "admin-staff")),
    allow(dead_code)
)]
enum Failed {
    /// The rule of the permission pages says no.
    Refused(String),
    Broke(String),
}

impl Change<'_> {
    /// `made_now`: the user made this very table, see [`share_new`].
    #[cfg_attr(
        not(any(feature = "tenancy", feature = "admin-staff")),
        allow(unused_variables, clippy::unused_async)
    )]
    async fn write(&self, page: &Page, store: Store, made_now: bool) -> Result<(), Failed> {
        match store {
            #[cfg(feature = "tenancy")]
            Store::Tenant => self.in_tenant(page, made_now).await,
            #[cfg(feature = "admin-staff")]
            Store::Staff => self.in_staff(page, made_now).await,
        }
    }

    #[cfg(feature = "tenancy")]
    async fn in_tenant(&self, page: &Page, made_now: bool) -> Result<(), Failed> {
        use rustango::auth::permissions::{grant_role_perm, revoke_role_perm, Grantor, RoleId};
        use rustango::core::UserId;
        use rustango::tenancy::TenancyError;
        let by = match &page.who {
            // No login at all, or an operator who may do everything here.
            None => Grantor::System,
            Some(w) if w.is_superuser && w.user_id.is_none() => Grantor::System,
            Some(_) if made_now => Grantor::System,
            // The rule of the permission pages: only what they hold, never
            // through a role of their own.
            Some(w) => match w.user_id {
                Some(id) => Grantor::User(UserId::new(id)),
                None => return Err(Failed::Refused(SUPERUSER.to_owned())),
            },
        };
        let role = RoleId::new(self.role.id);
        let done = if self.give {
            grant_role_perm(by, role, &self.codename, page.pool()).await
        } else {
            revoke_role_perm(by, role, &self.codename, page.pool()).await
        };
        done.map_err(|e| match e {
            TenancyError::GrantRefused(why) => {
                Failed::Refused(format!("The rights were not saved: {why}."))
            }
            e => Failed::Broke(e.to_string()),
        })
    }

    #[cfg(feature = "admin-staff")]
    async fn in_staff(&self, page: &Page, made_now: bool) -> Result<(), Failed> {
        use rustango::admin::staff::AdminRolePermission;
        use rustango::core::Column as _;
        use rustango::sql::FetcherPool as _;
        let broke = |e: rustango::sql::ExecError| Failed::Broke(e.to_string());
        let (table, action) = self.codename.split_once('.').unwrap_or_default();
        // The rule of the permission pages, as in a tenant.
        if !made_now && (self.role.mine || !page.ctx.holds(table, action)) {
            return Err(Failed::Refused(SUPERUSER.to_owned()));
        }
        if self.give {
            let mut row = AdminRolePermission::new(self.role.id, &*self.codename);
            return row.insert(page.pool()).await.map_err(broke);
        }
        let rows = AdminRolePermission::objects()
            .where_(AdminRolePermission::codename.eq(self.codename.clone()))
            .filter("role_id", self.role.id);
        for row in rows.fetch(page.pool()).await.map_err(broke)? {
            row.delete(page.pool()).await.map_err(broke)?;
        }
        Ok(())
    }
}

#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
const SUPERUSER: &str =
    "You can only share rights you have, and not with a role you are in. Ask a \
                         superuser.";
