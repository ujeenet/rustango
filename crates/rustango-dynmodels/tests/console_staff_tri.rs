//! Runtime tables on the staff permission pages: listed, granted, and in
//! force for the staff user, on every backend.

#![cfg(feature = "admin-staff")]

#[path = "console_tri/fixture.rs"]
mod fixture;

use fixture::{column, key, table, Site};
use rustango::admin::access::ConsoleAccess;
use rustango::admin::staff::{AdminRole, AdminRolePermission, AdminUserPermission, AdminUserRole};
use rustango::admin::AdminUser;
use rustango::auth::signed_cookie::SessionSecret;
use rustango::core::FieldType;
use rustango::sql::{FetcherPool as _, Pool};
use rustango::testkit::matrix::{drop_table, fresh_table};
use rustango::tri_dialect_test;
use rustango_dynmodels::{DataLoss, DynChange, DynIdent, DynTable, TableEditor};

const PASSWORD: &str = "runtime-staff-password-1";

async fn setup(pool: &Pool) {
    fixture::console();
    // Shared with other suites: create what is missing, never drop.
    rustango::testkit::migrate_framework(pool).await.unwrap();
    // `migrate` makes it in an app; without it the login refuses, as it
    // must when the second factor cannot be read.
    rustango::admin::totp_store::ensure_table(pool)
        .await
        .unwrap();
    rustango::orm::audit::ensure_table(pool).await.unwrap();
    for name in ["ud_parts", "ud_bolts"] {
        drop_table(pool, name).await;
    }
    fresh_table::<DynTable>(pool).await;
    fresh_table::<DynChange>(pool).await;
    let parts = table(
        "ud_parts",
        vec![key(), column("sku", FieldType::String, Some(40))],
    );
    let tables = TableEditor::new(&fixture::rules(), pool).unwrap();
    fixture::make(&tables, parts, "Spare parts").await;
}

fn unique(prefix: &str) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    format!("{prefix}{}", now.unwrap().as_nanos())
}

async fn user(pool: &Pool, prefix: &str, superuser: bool) -> AdminUser {
    let mut u = AdminUser::new_with_password(unique(prefix), PASSWORD, superuser).unwrap();
    u.insert(pool).await.unwrap();
    u
}

async fn signed_in(pool: &Pool, u: &AdminUser) -> Site {
    let app = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .with_session_auth(SessionSecret::from_bytes(vec![9u8; 32]))
        .console_access(ConsoleAccess::AccessAdmin)
        .build();
    let form = format!("_csrf=t&username={}&password={PASSWORD}", u.username);
    Site::sign_in(app, "/login", &form).await
}

/// The usual page offers a runtime table's codenames, and what it saves works.
async fn a_role_is_granted_a_runtime_table(pool: &Pool) {
    let root = signed_in(pool, &user(pool, "root", true).await).await;
    let form = root.ok("/rustango_admin_role_permissions/new").await;
    for action in ["add", "change", "delete", "view"] {
        assert!(
            form.contains(&format!("ud_parts.{action}")),
            "{action}: {form}"
        );
    }

    let clerk = user(pool, "clerk", false).await;
    let mut role = AdminRole::new(unique("role"), "");
    role.insert(pool).await.unwrap();
    let rid = *role.id.get().unwrap();
    AdminRolePermission::new(rid, "auth.access_admin")
        .insert(pool)
        .await
        .unwrap();
    let uid = *clerk.id.get().unwrap();
    AdminUserRole::new(uid, rid).insert(pool).await.unwrap();

    let site = signed_in(pool, &clerk).await;
    assert_eq!(site.get("/ud_parts").await.status, 404);
    let uri = "/rustango_admin_role_permissions";
    root.post(uri, &format!("role_id={rid}&codename=ud_parts.view"))
        .await
        .saved();
    let list = site.ok("/ud_parts").await;
    assert!(
        list.contains("Spare parts") && !list.contains("/ud_parts/new"),
        "{list}"
    );
    let refused = site.post("/ud_parts", "sku=x").await;
    assert_eq!(refused.status, 403, "{}", refused.body);
}

/// A table no spec row names cannot be granted.
async fn an_unknown_table_is_not_granted(pool: &Pool) {
    let root = signed_in(pool, &user(pool, "root", true).await).await;
    let mut role = AdminRole::new(unique("role"), "");
    role.insert(pool).await.unwrap();
    let rid = *role.id.get().unwrap();
    let body = format!("role_id={rid}&codename=ud_nope.view");
    let page = root.post("/rustango_admin_role_permissions", &body).await;
    assert_ne!(page.status, 303, "{}", page.body);
    let held = AdminRolePermission::objects()
        .filter("role_id", rid)
        .fetch(pool)
        .await;
    assert!(held.unwrap().is_empty());
}

/// A role gets a new table from its form, and more or less on its page.
async fn a_role_is_chosen_on_the_pages(pool: &Pool) {
    let maker = user(pool, "maker", false).await;
    let clerk = user(pool, "clerk", false).await;
    let (uid, cid) = (*maker.id.get().unwrap(), *clerk.id.get().unwrap());
    let rights = [
        "auth.access_admin",
        "dyn_table.view",
        "dyn_table.add",
        "dyn_table.change",
    ];
    for codename in rights {
        AdminUserPermission::new(uid, codename, true)
            .insert(pool)
            .await
            .unwrap();
    }
    AdminUserPermission::new(cid, "auth.access_admin", true)
        .insert(pool)
        .await
        .unwrap();
    let mut ids = Vec::new();
    for (name, member) in [("theirs", cid), ("own", uid)] {
        let mut role = AdminRole::new(unique(name), "");
        role.insert(pool).await.unwrap();
        let id = *role.id.get().unwrap();
        AdminUserRole::new(member, id).insert(pool).await.unwrap();
        ids.push(id);
    }
    let (theirs, own) = (ids[0], ids[1]);
    let site = signed_in(pool, &maker).await;
    let other = signed_in(pool, &clerk).await;
    let body = format!("label=Bolts&c0_name=Size&c0_kind=number&role_{theirs}=view");
    let made = site.post("/dyn_table/new", &body).await;
    assert_eq!(made.status, 303, "{}", made.body);
    other.ok("/ud_bolts").await;
    assert_eq!(other.post("/ud_bolts", "size=1").await.status, 403);

    let at = made.location.split('?').next().unwrap().to_owned();
    let save = format!("{at}/sharing");
    site.post(&save, &format!("role_{theirs}=edit"))
        .await
        .saved();
    other.post("/ud_bolts", "size=1").await.saved();
    site.post(&save, &format!("role_{theirs}=none"))
        .await
        .saved();
    assert_eq!(other.get("/ud_bolts").await.status, 404);
    // A role of their own is a superuser's to change.
    let refused = site.post(&save, &format!("role_{own}=view")).await;
    assert_eq!(refused.status, 403, "{}", refused.body);
}

/// A staff user who makes a table holds its four rights, and no more.
async fn staff_who_make_a_table_may_use_it(pool: &Pool) {
    let maker = user(pool, "maker", false).await;
    let uid = *maker.id.get().unwrap();
    for codename in ["auth.access_admin", "dyn_table.view", "dyn_table.add"] {
        AdminUserPermission::new(uid, codename, true)
            .insert(pool)
            .await
            .unwrap();
    }
    let site = signed_in(pool, &maker).await;
    let body = "label=Bolts&c0_name=Size&c0_kind=number";
    let made = site.post("/dyn_table/new", body).await;
    assert_eq!(made.status, 303, "{}", made.body);
    site.post("/ud_bolts", "size=8").await.saved();
    assert!(site.ok("/ud_bolts").await.contains('8'));
    assert_eq!(site.get("/ud_parts").await.status, 404);

    // The rights go with the table, so the next one of this name is closed.
    let tables = TableEditor::new(&fixture::rules(), pool).unwrap();
    let bolts = DynIdent::new("ud_bolts").unwrap();
    tables.drop_table(&bolts, DataLoss::Allow).await.unwrap();
    let next = table(
        "ud_bolts",
        vec![key(), column("size", FieldType::I64, None)],
    );
    fixture::make(&tables, next, "Bolts").await;
    assert_eq!(site.get("/ud_bolts").await.status, 404);
}

/// `create-admin-role --perm` takes a table that is there now, and no other.
async fn the_command_knows_the_tables(pool: &Pool) {
    let run = |name: String, perm: &'static str| async move {
        let args = ["create-admin-role", &name, "--perm", perm].map(str::to_owned);
        let mut out = Vec::new();
        let here = std::path::Path::new("./migrations");
        rustango::manage::migrate::run_with_writer(pool, here, args, &mut out)
            .await
            .map(|()| String::from_utf8(out).unwrap())
            .map_err(|e| e.to_string())
    };
    let out = run(unique("cli"), "ud_parts.view").await.unwrap();
    assert!(out.contains("granted `ud_parts.view`"), "{out}");
    let tables = TableEditor::new(&fixture::rules(), pool).unwrap();
    let parts = DynIdent::new("ud_parts").unwrap();
    for bad in ["ud_nope.view", "ud_parts.nope"] {
        let e = run(unique("cli"), bad).await.unwrap_err();
        assert!(e.contains(bad), "{e}");
    }
    tables.drop_table(&parts, DataLoss::Allow).await.unwrap();
    let e = run(unique("cli"), "ud_parts.view").await.unwrap_err();
    assert!(e.contains("ud_parts.view"), "{e}");
}

tri_dialect_test!(
    setup: setup,
    scenarios: [
        a_role_is_granted_a_runtime_table,
        an_unknown_table_is_not_granted,
        staff_who_make_a_table_may_use_it,
        a_role_is_chosen_on_the_pages,
        the_command_knows_the_tables,
    ],
);
