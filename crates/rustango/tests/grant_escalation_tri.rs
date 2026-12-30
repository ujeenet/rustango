//! The anti-escalation rule on the grant helpers, and the audit row each
//! grant change leaves, on every backend; the admin's grant forms.

#![cfg(feature = "tenancy")]

use rustango::auth::permissions::{
    assign_role, clear_user_perm, create_role, get_or_create_role, grant_role_perm, has_perm,
    remove_role, revoke_role_perm, set_user_perm, GrantRefusal, Grantor, RoleId, UserId,
};
use rustango::sql::Pool;
use rustango::tenancy::TenancyError;
use rustango::tri_dialect_test;

async fn setup(pool: &Pool) {
    // Shared with other suites: create what is missing, never drop.
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
}

fn unique(prefix: &str) -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}{n}")
}

async fn user(pool: &Pool, superuser: bool) -> UserId {
    let mut u = rustango::testkit::user();
    u.username = unique("ge");
    u.is_superuser = superuser;
    u.insert(pool).await.expect("user");
    u.user_id().expect("pk")
}

/// A non-superuser who may change every grant table and holds `ge_post.change`.
async fn manager(pool: &Pool) -> UserId {
    let uid = user(pool, false).await;
    for t in [
        "rustango_roles",
        "rustango_role_permissions",
        "rustango_user_roles",
        "rustango_user_permissions",
    ] {
        for a in ["add", "change", "delete"] {
            let codename = format!("{t}.{a}");
            set_user_perm(Grantor::System, uid, &codename, true, pool)
                .await
                .expect("grant");
        }
    }
    set_user_perm(Grantor::System, uid, "ge_post.change", true, pool)
        .await
        .expect("grant");
    uid
}

async fn role_with(pool: &Pool, codenames: &[&str]) -> RoleId {
    let role = create_role(&unique("ger"), "", pool).await.expect("role");
    for c in codenames {
        grant_role_perm(Grantor::System, role, c, pool)
            .await
            .expect("role grant");
    }
    role
}

fn refusal(r: Result<(), TenancyError>) -> GrantRefusal {
    match r {
        Err(TenancyError::GrantRefused(why)) => why,
        other => panic!("expected a grant refusal, got {other:?}"),
    }
}

fn not_held(codename: &str) -> GrantRefusal {
    GrantRefusal::NotHeld {
        codename: codename.to_owned(),
    }
}

/// A codename the grantor lacks can go to nobody: another user, a role, themselves.
async fn a_codename_not_held_cannot_be_granted(pool: &Pool) {
    let by = manager(pool).await;
    let other = user(pool, false).await;
    let role = role_with(pool, &[]).await;
    let g = Grantor::User(by);
    let r = refusal(set_user_perm(g, other, "ge_post.delete", true, pool).await);
    assert_eq!(r, not_held("ge_post.delete"));
    let r = refusal(grant_role_perm(g, role, "ge_post.delete", pool).await);
    assert_eq!(r, not_held("ge_post.delete"));
    let r = refusal(set_user_perm(g, by, "ge_post.delete", true, pool).await);
    assert_eq!(r, GrantRefusal::OwnGrants);
    assert!(!has_perm(other, "ge_post.delete", pool).await.unwrap());
    assert!(!has_perm(by, "ge_post.delete", pool).await.unwrap());
    // A codename held passes.
    set_user_perm(g, other, "ge_post.change", true, pool)
        .await
        .expect("held codename");
    grant_role_perm(g, role, "ge_post.change", pool)
        .await
        .expect("held codename");
    revoke_role_perm(g, role, "ge_post.change", pool)
        .await
        .expect("held codename");
    clear_user_perm(g, other, "ge_post.change", pool)
        .await
        .expect("held codename");
}

/// A role goes only to someone else, and only when every codename of it is held.
async fn a_role_needs_all_its_codenames(pool: &Pool) {
    let by = manager(pool).await;
    let other = user(pool, false).await;
    let g = Grantor::User(by);
    let wide = role_with(pool, &["ge_post.change", "ge_post.delete"]).await;
    let r = refusal(assign_role(g, other, wide, pool).await);
    assert_eq!(r, not_held("ge_post.delete"));
    assert!(!has_perm(other, "ge_post.delete", pool).await.unwrap());
    let narrow = role_with(pool, &["ge_post.change"]).await;
    assign_role(g, other, narrow, pool)
        .await
        .expect("held role");
    remove_role(g, other, narrow, pool)
        .await
        .expect("held role");
}

/// Nobody but a superuser changes their own roles or grants.
async fn own_roles_and_grants_are_off_limits(pool: &Pool) {
    let by = manager(pool).await;
    let g = Grantor::User(by);
    let empty = role_with(pool, &[]).await;
    let r = refusal(assign_role(g, by, empty, pool).await);
    assert_eq!(r, GrantRefusal::OwnGrants);
    let r = refusal(clear_user_perm(g, by, "ge_post.change", pool).await);
    assert_eq!(r, GrantRefusal::OwnGrants);
    // A role they belong to is theirs too.
    let mine = role_with(pool, &["ge_post.change"]).await;
    assign_role(Grantor::System, by, mine, pool).await.unwrap();
    let r = refusal(grant_role_perm(g, mine, "ge_post.change", pool).await);
    assert_eq!(r, GrantRefusal::OwnGrants);
    // A superuser may.
    let root = Grantor::User(user(pool, true).await);
    set_user_perm(root, by, "ge_post.delete", true, pool)
        .await
        .expect("superuser");
}

/// A denial that waits for an open grant of the same codename changes the row
/// that grant leaves; it is never dropped with an `Ok`.
async fn a_denial_that_waits_for_a_grant_still_lands(pool: &Pool) {
    use rustango::auth::permissions::UserPermission;
    use rustango::sql::{atomic, Auto, ExecError};
    let root = Grantor::User(user(pool, true).await);
    let other = user(pool, false).await;
    let (inserted, wait) = tokio::sync::oneshot::channel();
    let grant = atomic(pool, |_tx| {
        let pool = pool.clone();
        Box::pin(async move {
            let mut row = UserPermission {
                id: Auto::default(),
                user_id: other.get(),
                codename: "ge_post.delete".into(),
                granted: true,
                data: serde_json::json!({}),
            };
            row.insert(&pool).await?;
            inserted.send(()).unwrap();
            // Long enough for the denial to reach its insert and wait there.
            tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            Ok::<_, ExecError>(())
        })
    });
    let deny = async {
        wait.await.unwrap();
        set_user_perm(root, other, "ge_post.delete", false, pool).await
    };
    let (granted, denied) = tokio::join!(grant, deny);
    granted.expect("grant");
    denied.expect("deny");
    assert!(!has_perm(other, "ge_post.delete", pool).await.unwrap());
    let rows = rustango::sql::FetcherPool::fetch(
        UserPermission::objects().filter("user_id", other.get()),
        pool,
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].granted, "the denial is stored");
}

async fn audit_rows(pool: &Pool, table: &str, source: &str) -> Vec<String> {
    let filter = rustango::orm::audit::AuditFilter::default()
        .with_entity_table(Some(table.to_owned()))
        .with_source(Some(source.to_owned()));
    rustango::orm::audit::list(pool, &filter, 1000, 0)
        .await
        .expect("audit")
        .into_iter()
        .filter(|e| e.source == source)
        .map(|e| e.operation)
        .collect()
}

/// Each grant change leaves an audit row naming who made it.
async fn each_grant_change_is_audited(pool: &Pool) {
    let by = manager(pool).await;
    let other = user(pool, false).await;
    let g = Grantor::User(by);
    let source = format!("user:{by}");
    let role = role_with(pool, &[]).await;
    grant_role_perm(g, role, "ge_post.change", pool)
        .await
        .unwrap();
    revoke_role_perm(g, role, "ge_post.change", pool)
        .await
        .unwrap();
    let ops = audit_rows(pool, "rustango_role_permissions", &source).await;
    assert_eq!(ops.len(), 2, "{ops:?}");
    let narrow = role_with(pool, &["ge_post.change"]).await;
    assign_role(g, other, narrow, pool).await.unwrap();
    remove_role(g, other, narrow, pool).await.unwrap();
    let ops = audit_rows(pool, "rustango_user_roles", &source).await;
    assert_eq!(ops.len(), 2, "{ops:?}");
    set_user_perm(g, other, "ge_post.change", true, pool)
        .await
        .unwrap();
    set_user_perm(g, other, "ge_post.change", false, pool)
        .await
        .unwrap();
    // Unchanged: no row.
    set_user_perm(g, other, "ge_post.change", false, pool)
        .await
        .unwrap();
    clear_user_perm(g, other, "ge_post.change", pool)
        .await
        .unwrap();
    let mut ops = audit_rows(pool, "rustango_user_permissions", &source).await;
    ops.sort();
    assert_eq!(ops, ["create", "delete", "update"], "{ops:?}");
    // A refused change writes nothing.
    let before = audit_rows(pool, "rustango_user_permissions", &source)
        .await
        .len();
    let _ = set_user_perm(g, other, "ge_post.delete", true, pool).await;
    let after = audit_rows(pool, "rustango_user_permissions", &source)
        .await
        .len();
    assert_eq!(before, after);
}

/// The `create` audit rows of one row.
async fn creates(pool: &Pool, table: &str, pk: i64) -> usize {
    rustango::orm::audit::fetch_for_entity(pool, table, &pk.to_string())
        .await
        .expect("audit")
        .iter()
        .filter(|e| e.operation == "create")
        .count()
}

/// Two calls racing to make the same grant row leave one `create` row:
/// only the call whose insert went in audits it.
async fn racing_writes_audit_one_create(pool: &Pool) {
    use rustango::auth::permissions::{RolePermission, UserPermission, UserRole};
    use rustango::sql::FetcherPool as _;
    // Two racers: three ON DUPLICATE KEY writers of one key can deadlock on MySQL.
    const ROUNDS: usize = 8;
    let g = Grantor::User(user(pool, true).await);
    for _ in 0..ROUNDS {
        let role = role_with(pool, &[]).await;
        let other = user(pool, false).await;
        let name = unique("ger_race");
        let start = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let racer = || {
            let (p, name, start) = (pool.clone(), name.clone(), start.clone());
            tokio::spawn(async move {
                start.wait().await;
                grant_role_perm(g, role, "ge_race.go", &p)
                    .await
                    .expect("grant");
                assign_role(g, other, role, &p).await.expect("assign");
                set_user_perm(g, other, "ge_race.go", true, &p)
                    .await
                    .expect("set");
                get_or_create_role(&name, "", &p).await.expect("role")
            })
        };
        let (a, b) = (racer(), racer());
        let (a, b) = (a.await.unwrap(), b.await.unwrap());
        assert_eq!(a, b);
        assert_eq!(creates(pool, "rustango_roles", a.get()).await, 1, "role");
        let id = |r: &rustango::sql::Auto<i64>| *r.get().unwrap();
        let perm = RolePermission::objects()
            .filter("role_id", role.get())
            .fetch(pool);
        let perm = id(&perm.await.unwrap()[0].id);
        assert_eq!(
            creates(pool, "rustango_role_permissions", perm).await,
            1,
            "role perm"
        );
        let member = UserRole::objects()
            .filter("role_id", role.get())
            .fetch(pool);
        let member = id(&member.await.unwrap()[0].id);
        assert_eq!(
            creates(pool, "rustango_user_roles", member).await,
            1,
            "membership"
        );
        let own = UserPermission::objects()
            .filter("user_id", other.get())
            .fetch(pool);
        let own = id(&own.await.unwrap()[0].id);
        assert_eq!(
            creates(pool, "rustango_user_permissions", own).await,
            1,
            "user perm"
        );
    }
}

/// An unmanaged role, as a user would make it in the admin.
async fn unmanaged_role(pool: &Pool, name: &str) -> i64 {
    let mut r = rustango::auth::permissions::Role {
        id: rustango::sql::Auto::default(),
        name: name.to_owned(),
        description: String::new(),
        data: serde_json::json!({}),
        managed: false,
    };
    r.insert(pool).await.expect("unmanaged role");
    *r.id.get().unwrap()
}

/// Seeds find only managed roles by name: an unmanaged one with the name is
/// refused, never adopted, until an operator adopts it.
async fn seeds_find_only_managed_roles(pool: &Pool) {
    let seeded = unique("ges");
    let made = create_role(&seeded, "", pool).await.unwrap();
    assert_eq!(get_or_create_role(&seeded, "", pool).await.unwrap(), made);

    let squat = unique("gesq");
    let id = unmanaged_role(pool, &squat).await;
    match get_or_create_role(&squat, "", pool).await {
        Err(TenancyError::GrantRefused(GrantRefusal::Unmanaged { name })) => {
            assert_eq!(name, squat)
        }
        other => panic!("expected an unmanaged refusal, got {other:?}"),
    }
    let adopted = rustango::auth::permissions::adopt_role(&squat, pool)
        .await
        .unwrap();
    assert_eq!(adopted.get(), id);
    assert_eq!(
        get_or_create_role(&squat, "", pool).await.unwrap().get(),
        id
    );
    let ops: Vec<String> =
        rustango::orm::audit::fetch_for_entity(pool, "rustango_roles", &id.to_string())
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.operation)
            .collect();
    assert!(ops.contains(&"update".to_owned()), "{ops:?}");
}

/// A name over its column is refused before any write, on every backend:
/// never a driver error mid-sync, never cut into a different name.
async fn over_long_names_are_refused_before_any_write(pool: &Pool) {
    use rustango::auth::permissions::{
        max_codename_len, max_role_name_len, Role, RolePermission, UserPermission,
    };
    use rustango::core::Model as _;
    use rustango::sql::FetcherPool as _;
    let over = |max: u32| "x".repeat(max as usize + 1);
    let too_long = |r: Result<(), TenancyError>| match refusal(r) {
        GrantRefusal::TooLong { max, actual, .. } => assert!(actual > max, "{actual} <= {max}"),
        other => panic!("expected TooLong, got {other:?}"),
    };
    let role = role_with(pool, &[]).await;
    let uid = user(pool, false).await;
    let g = Grantor::System;
    let codename = format!("{}{}", unique("gel"), over(max_codename_len()));
    too_long(grant_role_perm(g, role, &codename, pool).await);
    too_long(revoke_role_perm(g, role, &codename, pool).await);
    too_long(set_user_perm(g, uid, &codename, true, pool).await);
    too_long(set_user_perm(g, uid, &codename, false, pool).await);
    too_long(clear_user_perm(g, uid, &codename, pool).await);
    let name = format!("{}{}", unique("gel"), over(max_role_name_len()));
    too_long(create_role(&name, "", pool).await.map(|_| ()));
    too_long(get_or_create_role(&name, "", pool).await.map(|_| ()));
    let described = Role::SCHEMA.field("description").and_then(|f| f.max_length);
    let description = over(described.expect("description max_length"));
    too_long(
        create_role(&unique("gel"), &description, pool)
            .await
            .map(|_| ()),
    );
    too_long(
        rustango::auth::permissions::seed_reserved_codename(pool, "auth", &codename, "").await,
    );
    // Nothing went in, not even a cut copy.
    let role_rows = RolePermission::objects()
        .filter("role_id", role.get())
        .fetch(pool)
        .await
        .unwrap();
    assert!(role_rows.is_empty(), "{role_rows:?}");
    let user_rows = UserPermission::objects()
        .filter("user_id", uid.get())
        .fetch(pool)
        .await
        .unwrap();
    assert!(user_rows.is_empty(), "{user_rows:?}");
    let prefix = &name[..max_role_name_len() as usize];
    let roles = Role::objects()
        .filter("name", prefix.to_owned())
        .fetch(pool)
        .await
        .unwrap();
    assert!(roles.is_empty(), "{roles:?}");
    // At the limit it goes in.
    let exact = "x".repeat(max_codename_len() as usize);
    grant_role_perm(g, role, &exact, pool)
        .await
        .expect("codename at the limit");
    revoke_role_perm(g, role, &exact, pool)
        .await
        .expect("codename at the limit");
}

/// A second seed of a codename writes nothing and keeps the first name; the
/// same codename under another table is its own row.
async fn a_reseeded_codename_keeps_its_row(pool: &Pool) {
    use rustango::auth::permissions::{seed_reserved_codename, Permission};
    use rustango::sql::FetcherPool as _;
    let codename = unique("ges.");
    for (table, name) in [("auth", "First"), ("auth", "Second"), ("other", "Third")] {
        seed_reserved_codename(pool, table, &codename, name)
            .await
            .expect("seed");
    }
    let rows: Vec<Permission> = Permission::objects()
        .filter("codename", codename.clone())
        .fetch(pool)
        .await
        .unwrap();
    let mut got: Vec<_> = rows
        .iter()
        .map(|r| (r.perm_table.as_str(), r.name.as_str()))
        .collect();
    got.sort_unstable();
    assert_eq!(got, [("auth", "First"), ("other", "Third")]);
}

/// The codenames a grant form of the admin suggests, and the form.
async fn suggested(admin: rustango::admin::Builder, uri: &str) -> (Vec<String>, String) {
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;
    let req = axum::http::Request::builder().uri(uri);
    let req = req.body(axum::body::Body::empty()).unwrap();
    let res = admin.admin_prefix("").build().oneshot(req).await.unwrap();
    assert_eq!(res.status(), 200, "{uri}");
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&body).into_owned();
    let list = body
        .split_once(r#"<datalist id="codename_options">"#)
        .and_then(|(_, rest)| rest.split_once("</datalist>"))
        .unwrap_or_else(|| panic!("no list on {uri}: {body}"))
        .0;
    let names = list.split(r#"<option value=""#).skip(1);
    let names = names.map(|o| o.split('"').next().unwrap().to_owned());
    (names.collect(), body)
}

/// The grant forms suggest the codenames of the served tables and stay a
/// text box; a user is shown only what they hold on tables they see.
async fn the_grant_forms_suggest_codenames(pool: &Pool) {
    let admin = || rustango::admin::Builder::new(pool.clone());
    let has = |names: &[String], c: &str| names.iter().any(|n| n == c);
    for t in ["rustango_role_permissions", "rustango_user_permissions"] {
        let uri = format!("/{t}/new");
        for admin in [admin(), admin().tenant_mode()] {
            let (names, body) = suggested(admin, &uri).await;
            for c in [
                "rustango_users.change",
                "auth.access_admin",
                "rustango_audit_log.view_feed",
            ] {
                assert!(has(&names, c), "{t}: {c}: {names:?}");
            }
            assert!(
                body.contains(r#"<input type="text" name="codename" list="codename_options""#),
                "{body}"
            );
        }
        let only = admin().show_only([t, "rustango_roles"]);
        let (names, _) = suggested(only, &uri).await;
        assert!(has(&names, "rustango_roles.add"), "{names:?}");
        assert!(!has(&names, "rustango_users.change"), "{names:?}");

        let held = [
            format!("{t}.view"),
            format!("{t}.add"),
            // No `view`: the user does not see this table.
            "rustango_users.change".to_owned(),
        ];
        let (names, body) = suggested(admin().with_user_perms(held), &uri).await;
        assert_eq!(names, [format!("{t}.add"), format!("{t}.view")], "{body}");
    }
}

/// A codename of the app's own, on no list, is saved and shown again.
async fn an_own_codename_is_saved_from_the_form(pool: &Pool) {
    use rustango::auth::permissions::RolePermission;
    use rustango::sql::FetcherPool as _;
    use tower::ServiceExt as _;
    let role = role_with(pool, &["ge_app.publish"]).await;
    let row = RolePermission::objects()
        .filter("role_id", role.get())
        .fetch(pool)
        .await
        .unwrap()
        .remove(0);
    let edit = format!("/rustango_role_permissions/{}", row.id.get().unwrap());
    let admin = || rustango::admin::Builder::new(pool.clone()).admin_prefix("");
    let (names, body) = suggested(admin(), &format!("{edit}/edit")).await;
    assert!(!names.contains(&"ge_app.publish".to_owned()), "{names:?}");
    assert!(body.contains(r#"value="ge_app.publish""#), "{body}");
    let req = axum::http::Request::builder()
        .method("POST")
        .uri(&edit)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(axum::body::Body::from(format!(
            "role_id={role}&codename=ge_app.unpublish"
        )))
        .unwrap();
    let res = admin().build().oneshot(req).await.unwrap();
    assert_eq!(res.status(), 303);
    let row = RolePermission::objects()
        .filter("role_id", role.get())
        .fetch(pool)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(row.codename, "ge_app.unpublish");
}

tri_dialect_test!(
    setup: setup,
    scenarios: [
        the_grant_forms_suggest_codenames,
        an_own_codename_is_saved_from_the_form,
        a_codename_not_held_cannot_be_granted,
        a_role_needs_all_its_codenames,
        own_roles_and_grants_are_off_limits,
        each_grant_change_is_audited,
        racing_writes_audit_one_create,
        a_denial_that_waits_for_a_grant_still_lands,
        seeds_find_only_managed_roles,
        over_long_names_are_refused_before_any_write,
        a_reseeded_codename_keeps_its_row,
    ],
);

/// No ViewSet serves a grant table, so none can write one.
#[cfg(feature = "admin")]
#[test]
fn no_viewset_serves_a_grant_table() {
    use rustango::auth::permissions::{Role, RolePermission, UserPermission, UserRole};
    use rustango::core::Model as _;
    for schema in [
        Role::SCHEMA,
        RolePermission::SCHEMA,
        UserRole::SCHEMA,
        UserPermission::SCHEMA,
    ] {
        let built = std::panic::catch_unwind(|| {
            rustango::api::viewset::ViewSet::for_model(schema, &["id"])
        });
        assert!(built.is_err(), "{} served by a ViewSet", schema.table);
    }
}
