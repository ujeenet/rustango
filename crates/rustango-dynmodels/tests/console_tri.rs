//! Runtime tables in the tenant admin's own pages, on two tenants: every
//! backend, and Postgres in both tenant modes.

#![cfg(all(feature = "console", feature = "tenancy"))]

#[path = "../../rustango/tests/support/browser_form.rs"]
mod browser;
#[path = "console_tri/fixture.rs"]
mod fixture;

use fixture::{column, key, live, spec_of, table, Site};
use rustango::auth::permissions::{
    create_role, grant_role_perm, set_user_perm, Grantor, Permission, RolePermission,
    UserPermission,
};
use rustango::core::{FieldType, Model as _, ModelSchema};
use rustango::orm::audit::{self, AuditFilter, AuditLog};
use rustango::sql::{FetcherPool as _, Pool};
use rustango::tenancy::TenantDb;
use rustango::testkit::matrix::drop_table;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango_dynmodels::{
    DataLoss, DynColumn, DynIdent, DynModelSpec, DynOnDelete, DynType, TableEditor,
};
use serde_json::{json, Value};

const PARTS: &str = "ud_parts";

/// Tenant A's parts, with two columns no page may show.
fn parts_a() -> &'static ModelSchema {
    let mut sku = column("sku", FieldType::String, Some(40));
    sku.unique = true;
    let mut note = column("note", FieldType::String, Some(80));
    let mut api_key = column("api_key", FieldType::String, Some(80));
    let mut shelf_mark = column("shelf_mark", FieldType::String, Some(80));
    for f in [&mut note, &mut api_key, &mut shelf_mark] {
        f.nullable = true;
    }
    let qty = column("qty", FieldType::I32, None);
    table(PARTS, vec![key(), sku, qty, note, api_key, shelf_mark])
}

/// The same name in tenant B, another shape.
fn parts_b() -> &'static ModelSchema {
    let city = column("city", FieldType::String, Some(40));
    table(PARTS, vec![key(), city])
}

/// Both tenants with their `ud_parts`, and `ud_only_b` in B.
async fn stock<DB: TenantDb>(tt: &TwoTenants<DB>) {
    fixture::console();
    tt.create_tables(&fixture::own_tables()).await.unwrap();
    make(tt, Side::A, parts_a(), "Spare parts").await;
    make(tt, Side::B, parts_b(), "").await;
    let only = table(
        "ud_only_b",
        vec![key(), column("city", FieldType::String, Some(40))],
    );
    make(tt, Side::B, only, "Only B").await;
}

async fn editor<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side) -> TableEditor {
    let tables = TableEditor::for_tenant(&fixture::rules(), tt.pools(), tt.org(side)).await;
    tables.unwrap()
}

async fn make<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side, shape: &ModelSchema, label: &str) {
    fixture::make(&editor(tt, side).await, shape, label).await;
}

/// The table made again as `shape`.
async fn remake<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side, shape: &ModelSchema) {
    let tables = editor(tt, side).await;
    let name = DynIdent::new(shape.table).unwrap();
    tables.drop_table(&name, DataLoss::Allow).await.unwrap();
    fixture::make(&tables, shape, "Spare parts").await;
}

async fn add(pool: &Pool, table: &str, row: Value) {
    let Value::Object(row) = row else {
        panic!("a row is an object")
    };
    live(pool, table).await.insert(&row, pool).await.unwrap();
}

/// Every row of `table`, secrets too, by key.
async fn rows(pool: &Pool, table: &str) -> Vec<Value> {
    let model = live(pool, table).await;
    let all = model.objects().with_secrets().order_by_asc("id");
    let rows = all.fetch(pool).await.unwrap();
    rows.into_iter()
        .map(|r| Value::Object(r.into_map()))
        .collect()
}

/// `(operation, key)` of every audit entry on `table`, oldest first.
async fn audited(pool: &Pool, table: &str) -> Vec<(String, String)> {
    let of = AuditFilter::default().with_entity_table(Some(table.to_owned()));
    let mut found = audit::list(pool, &of, 100, 0).await.unwrap();
    found.sort_by_key(|e| e.id);
    found
        .into_iter()
        .map(|e| (e.operation, e.entity_pk))
        .collect()
}

/// Where each of `texts` starts in `page`; all must be there, in order.
fn in_order(page: &str, texts: &[&str]) {
    let at: Vec<usize> = texts
        .iter()
        .map(|t| page.find(t).unwrap_or_else(|| panic!("no {t} in {page}")))
        .collect();
    assert!(at.is_sorted(), "{texts:?} at {at:?}");
}

async fn the_list_sorts_searches_and_pages<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    let pool = tt.pool(Side::A).await.unwrap();
    for n in 1..=55 {
        let row = json!({"sku": format!("sku-{n:03}"), "qty": 1000 - n, "note": "bolt"});
        add(&pool, PARTS, row).await;
    }
    let a = Site::open(tt, Side::A);
    let page = a.ok("/ud_parts").await;
    assert!(page.contains("Spare parts"), "{page}");
    assert!(!page.contains("__dyn"), "an internal name shows: {page}");
    in_order(
        &a.ok("/ud_parts?sort=qty").await,
        &["sku-055", "sku-054", "sku-030"],
    );
    in_order(
        &a.ok("/ud_parts?sort=-qty").await,
        &["sku-001", "sku-002", "sku-030"],
    );

    let first = a.ok("/ud_parts?sort=sku").await;
    let second = a.ok("/ud_parts?sort=sku&page=2").await;
    assert!(
        first.contains("sku-001") && !first.contains("sku-055"),
        "{first}"
    );
    assert!(
        second.contains("sku-055") && !second.contains("sku-001"),
        "{second}"
    );

    let hit = a.ok("/ud_parts?q=sku-042").await;
    assert!(hit.contains("sku-042") && !hit.contains("sku-041"), "{hit}");
    let by_field = a.ok("/ud_parts?qty=999").await;
    assert!(
        by_field.contains("sku-001") && !by_field.contains("sku-002"),
        "{by_field}"
    );
}

async fn rows_are_made_changed_and_deleted_with_an_audit_entry<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    let pool = tt.pool(Side::A).await.unwrap();
    let a = Site::open(tt, Side::A);
    let form = a.ok("/ud_parts/new").await;
    assert!(
        form.contains(r#"name="sku""#) && form.contains(r#"name="qty""#),
        "{form}"
    );
    for sku in ["one", "two", "three"] {
        a.post("/ud_parts", &format!("sku={sku}&qty=5&note="))
            .await
            .saved();
    }
    let ids: Vec<String> = rows(&pool, PARTS)
        .await
        .iter()
        .map(|r| r["id"].to_string())
        .collect();
    let [one, two, three] = &ids[..] else {
        panic!("three rows, not {ids:?}")
    };

    let form = a.ok(&format!("/ud_parts/{one}/edit")).await;
    assert!(form.contains(r#"value="one""#), "{form}");
    a.post(&format!("/ud_parts/{one}"), "sku=uno&qty=6&note=oiled")
        .await
        .saved();
    let row = &rows(&pool, PARTS).await[0];
    assert_eq!(
        (&row["sku"], &row["qty"], &row["note"]),
        (&json!("uno"), &json!(6), &json!("oiled"))
    );
    let detail = a.ok(&format!("/ud_parts/{one}")).await;
    assert!(
        detail.contains("uno") && detail.contains("oiled"),
        "{detail}"
    );

    a.post(&format!("/ud_parts/{one}/delete"), "").await.saved();
    let both = format!("action=delete_selected&_selected={two}&_selected={three}");
    let asked = a
        .post("/ud_parts/__action", &format!("{both}&_ask=1"))
        .await;
    assert_eq!(
        asked.status, 200,
        "the question comes first: {}",
        asked.body
    );
    assert_eq!(rows(&pool, PARTS).await.len(), 2);
    a.post("/ud_parts/__action", &both).await.saved();
    assert_eq!(rows(&pool, PARTS).await, Vec::<Value>::new());

    let mut log = audited(&pool, PARTS).await;
    // One bulk delete writes its entries in no set order.
    log[5..].sort();
    let want = [
        ("create", one),
        ("create", two),
        ("create", three),
        ("update", one),
        ("delete", one),
        ("delete", two),
        ("delete", three),
    ];
    assert_eq!(log, want.map(|(op, id)| (op.to_owned(), id.clone())));
    let log = a.ok("/audit?entity_table=ud_parts").await;
    assert!(log.contains("ud_parts"), "{log}");
}

/// A save of one field keeps what another user stored in the others: a
/// runtime table's row, and a tenant user.
async fn an_edit_writes_only_what_changed<DB: TenantDb>(tt: &TwoTenants<DB>) {
    use rustango::auth::User;
    stock(tt).await;
    let pool = tt.pool(Side::A).await.unwrap();
    let a = Site::open(tt, Side::A);
    a.post("/ud_parts", "sku=bolt&qty=10&note=").await.saved();
    let id = rows(&pool, PARTS).await[0]["id"].to_string();
    let uri = format!("/ud_parts/{id}");
    let mine = browser::browser_form(&a.ok(&format!("{uri}/edit")).await);
    a.post(&uri, "sku=bolt&qty=7&note=sold").await.saved();
    a.post(&uri, &mine.set("sku", "nut").body()).await.saved();
    let row = &rows(&pool, PARTS).await[0];
    assert_eq!(
        (&row["sku"], &row["qty"], &row["note"]),
        (&json!("nut"), &json!(7), &json!("sold")),
        "the other edit was undone"
    );
    let log = audited(&pool, PARTS).await.len();
    let same = browser::browser_form(&a.ok(&format!("{uri}/edit")).await);
    a.post(&uri, &same.body()).await.saved();
    assert_eq!(audited(&pool, PARTS).await.len(), log);

    let boss = person(
        tt,
        "boss",
        &["rustango_users.view", "rustango_users.change"],
    )
    .await;
    let staff = tt.seed_users(Side::A, &["staff"], "some-password-1").await;
    let mut staff = staff.unwrap().remove(0);
    let id = staff.user_id().unwrap();
    let uri = format!("/rustango_users/{id}");
    let mine = browser::browser_form(&boss.ok(&format!("{uri}/edit")).await);
    assert!(!mine.has("shown-password_hash"));
    staff.active = false;
    staff.save(&pool).await.unwrap();
    let mine = mine.set("username", "renamed");
    boss.post(&uri, &mine.body()).await.saved();
    let now = User::objects().filter("id", id).fetch(&pool).await;
    let now = now.unwrap().remove(0);
    assert_eq!(now.username, "renamed");
    assert!(!now.active, "the edit switched the account on again");
    assert_eq!(now.password_hash, staff.password_hash);
}

/// No audit entry, no change: both are one transaction.
async fn a_write_that_cannot_be_audited_is_undone<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    let pool = tt.pool(Side::A).await.unwrap();
    add(&pool, PARTS, json!({"sku": "kept", "qty": 1})).await;
    let before = rows(&pool, PARTS).await;
    let id = before[0]["id"].to_string();
    let ddl = tt.pools().ddl_pool(tt.org(Side::A)).await.unwrap();
    drop_table(&ddl, AuditLog::SCHEMA.table).await;

    let a = Site::open(tt, Side::A);
    for (uri, body) in [
        ("/ud_parts".to_owned(), "sku=lost&qty=1".to_owned()),
        (format!("/ud_parts/{id}"), "sku=lost&qty=2".to_owned()),
        (format!("/ud_parts/{id}/delete"), String::new()),
        (
            "/ud_parts/__action".to_owned(),
            format!("action=delete_selected&_selected={id}"),
        ),
    ] {
        let r = a.post(&uri, &body).await;
        assert_ne!(r.status, 303, "{uri}: {}", r.body);
        assert_eq!(rows(&pool, PARTS).await, before, "{uri}");
    }
}

async fn a_refused_form_comes_back_with_what_was_typed<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    let pool = tt.pool(Side::A).await.unwrap();
    for sku in ["taken", "other"] {
        add(&pool, PARTS, json!({"sku": sku, "qty": 1})).await;
    }
    let before = rows(&pool, PARTS).await;
    let other = before[1]["id"].to_string();
    let a = Site::open(tt, Side::A);
    for uri in ["/ud_parts".to_owned(), format!("/ud_parts/{other}")] {
        let bad = a.post(&uri, "sku=fresh&qty=many&note=typed-note").await;
        assert!(bad.body.contains(r#"value="many""#), "{uri}: {}", bad.body);
        assert!(bad.body.contains("typed-note"), "{uri}: {}", bad.body);
        let clash = a.post(&uri, "sku=taken&qty=7&note=typed-note").await;
        assert!(
            clash.body.contains("already exists"),
            "{uri}: {}",
            clash.body
        );
        assert!(
            clash.body.contains("A Spare parts with this"),
            "{uri}: {}",
            clash.body
        );
        assert!(clash.body.contains("typed-note"), "{uri}: {}", clash.body);
    }
    // Plain words about the column, no Rust and no internal name.
    let long = "x".repeat(41);
    for (body, words) in [
        ("sku=&qty=1".to_owned(), "is required"),
        ("qty=1".to_owned(), "is required"),
        (format!("sku={long}&qty=1"), "at most 40"),
    ] {
        let page = a.post("/ud_parts", &body).await.body;
        assert!(page.contains(words), "{words}: {page}");
        assert!(
            !page.contains("missing from the form") && !page.contains("ud_parts.sku"),
            "{page}"
        );
    }
    assert_eq!(rows(&pool, PARTS).await, before);
}

/// Each codename opens its own pages and no other.
async fn a_user_needs_the_codename_of_each_page<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    let pool = tt.pool(Side::A).await.unwrap();
    add(&pool, PARTS, json!({"sku": "seen", "qty": 1})).await;
    let id = rows(&pool, PARTS).await[0]["id"].to_string();
    let user = tt
        .seed_users(Side::A, &["clerk"], "clerk-password-1")
        .await
        .unwrap()
        .remove(0);
    let grant = |codename: &'static str| {
        let (pool, id) = (pool.clone(), user.user_id().unwrap());
        async move {
            set_user_perm(Grantor::System, id, codename, true, &pool)
                .await
                .unwrap();
        }
    };
    grant("auth.access_admin").await;
    let a = Site::login(tt, Side::A, &user);

    // Without `view` the table does not exist, whatever else is held.
    grant("ud_parts.add").await;
    grant("ud_parts.change").await;
    grant("ud_parts.delete").await;
    let edit = format!("/ud_parts/{id}/edit");
    for uri in ["/ud_parts", "/ud_parts/new", &edit] {
        assert_eq!(a.get(uri).await.status, 404, "{uri}");
    }
    assert_eq!(a.post("/ud_parts", "sku=x&qty=1").await.status, 404);

    grant("ud_parts.view").await;
    let list = a.ok("/ud_parts").await;
    assert!(
        list.contains("seen") && list.contains("/ud_parts/new"),
        "{list}"
    );
    a.post("/ud_parts", "sku=mine&qty=1").await.saved();

    // `view` alone reads and writes nothing.
    let reader = tt
        .seed_users(Side::A, &["reader"], "reader-password-1")
        .await
        .unwrap()
        .remove(0);
    for codename in ["auth.access_admin", "ud_parts.view"] {
        let id = reader.user_id().unwrap();
        set_user_perm(Grantor::System, id, codename, true, &pool)
            .await
            .unwrap();
    }
    let r = Site::login(tt, Side::A, &reader);
    let list = r.ok("/ud_parts").await;
    assert!(
        list.contains("seen") && !list.contains("/ud_parts/new"),
        "{list}"
    );
    let before = rows(&pool, PARTS).await;
    for (uri, body) in [
        ("/ud_parts".to_owned(), "sku=no&qty=1".to_owned()),
        (format!("/ud_parts/{id}"), "sku=no&qty=1".to_owned()),
        (format!("/ud_parts/{id}/delete"), String::new()),
        (
            "/ud_parts/__action".to_owned(),
            format!("action=delete_selected&_selected={id}"),
        ),
    ] {
        let status = r.post(&uri, &body).await.status;
        assert_eq!(status, 403, "{uri}");
    }
    assert_eq!(rows(&pool, PARTS).await, before);
}

async fn a_tenant_sees_only_its_own_tables<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    let (pa, pb) = (
        tt.pool(Side::A).await.unwrap(),
        tt.pool(Side::B).await.unwrap(),
    );
    add(&pa, PARTS, json!({"sku": "from-a", "qty": 1})).await;
    add(&pb, PARTS, json!({"city": "from-b"})).await;
    let (a, b) = (Site::open(tt, Side::A), Site::open(tt, Side::B));
    // In turns: one tenant's shape must not serve the other.
    for _ in 0..2 {
        let page = a.ok("/ud_parts").await;
        assert!(
            page.contains("from-a") && page.contains("sort=qty"),
            "{page}"
        );
        assert!(
            !page.contains("from-b") && !page.contains("sort=city"),
            "{page}"
        );
        let page = b.ok("/ud_parts").await;
        assert!(
            page.contains("from-b") && page.contains("sort=city"),
            "{page}"
        );
        assert!(
            !page.contains("from-a") && !page.contains("sort=qty"),
            "{page}"
        );
        // No label in the spec row: the name without its prefix.
        assert!(
            page.contains("Parts") && !page.contains("Spare parts"),
            "{page}"
        );
    }
    b.post("/ud_parts", "city=Oslo").await.saved();
    assert_eq!(rows(&pb, PARTS).await.len(), 2);
    assert_eq!(rows(&pa, PARTS).await.len(), 1);

    b.ok("/ud_only_b").await;
    let unknown = a.get("/no_such_table").await;
    assert_eq!(unknown.status, 404);
    for uri in [
        "/ud_only_b",
        "/ud_only_b/new",
        "/ud_nope",
        "/ud_only_b/1/edit",
    ] {
        assert_eq!(a.get(uri).await.status, 404, "{uri}");
    }
    let r = a.post("/ud_only_b", "city=Rome").await;
    assert_eq!(r.status, 404);
    // A table without a spec row is unknown, prefix or not.
    let ddl = tt.pools().ddl_pool(tt.org(Side::A)).await.unwrap();
    let bare = table(
        "ud_bare",
        vec![key(), column("city", FieldType::String, Some(40))],
    );
    rustango::testkit::create_tables(&ddl, &[bare])
        .await
        .unwrap();
    assert_eq!(a.get("/ud_bare").await.status, 404);
}

/// The next request sees the table as it is now, on connections that
/// already read its old shape.
async fn a_table_may_change_or_go_between_two_requests<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    let pool = tt.pool(Side::A).await.unwrap();
    let a = Site::open(tt, Side::A);
    a.post("/ud_parts", "sku=old&qty=1").await.saved();
    for _ in 0..3 {
        a.ok("/ud_parts").await;
        a.ok("/ud_parts?sort=qty").await;
    }

    // `qty` keeps its name and becomes text; `note` goes, `city` comes.
    let mut sku = column("sku", FieldType::String, Some(40));
    sku.unique = true;
    let next = vec![
        key(),
        sku,
        column("qty", FieldType::String, Some(20)),
        column("city", FieldType::String, Some(40)),
    ];
    remake(tt, Side::A, table(PARTS, next)).await;
    add(
        &pool,
        PARTS,
        json!({"sku": "s", "qty": "a pair", "city": "Oslo"}),
    )
    .await;
    for _ in 0..3 {
        let page = a.ok("/ud_parts").await;
        assert!(
            page.contains("a pair") && page.contains("sort=city") && !page.contains("sort=note"),
            "{page}"
        );
        a.ok("/ud_parts?sort=qty").await;
    }
    a.post("/ud_parts", "sku=new&qty=a+few&city=Rome")
        .await
        .saved();
    let page = a.ok("/ud_parts").await;
    assert!(page.contains("a few") && page.contains("Rome"), "{page}");
    let id = rows(&pool, PARTS).await[0]["id"].to_string();
    a.post(&format!("/ud_parts/{id}"), "sku=s&qty=many&city=Rome")
        .await
        .saved();
    assert_eq!(rows(&pool, PARTS).await[0]["qty"], json!("many"));
    // A column that is gone: the form says so by not having it.
    assert!(!a.ok("/ud_parts/new").await.contains(r#"name="note""#));

    // The table changed and its spec row did not: the page says what is wrong.
    let ddl = tt.pools().ddl_pool(tt.org(Side::A)).await.unwrap();
    drop_table(&ddl, PARTS).await;
    rustango::testkit::create_tables(&ddl, &[parts_a()])
        .await
        .unwrap();
    let drifted = a.get("/ud_parts").await;
    assert_eq!(drifted.status, 409, "{}", drifted.body);
    assert!(
        drifted.body.contains("no longer fits its description"),
        "{}",
        drifted.body
    );

    // Gone, its spec row still there.
    drop_table(&ddl, PARTS).await;
    assert_eq!(a.get("/ud_parts").await.status, 404);
    assert_eq!(a.post("/ud_parts", "sku=x&qty=1&city=Y").await.status, 404);
}

async fn secret_columns_are_never_shown_or_written<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    let pool = tt.pool(Side::A).await.unwrap();
    let row = json!({"sku": "s1", "qty": 1, "api_key": "KEY-VALUE", "shelf_mark": "MARK-VALUE"});
    add(&pool, PARTS, row).await;
    let id = rows(&pool, PARTS).await[0]["id"].to_string();
    let a = Site::open(tt, Side::A);
    for uri in [
        "/ud_parts".to_owned(),
        "/ud_parts?q=KEY".to_owned(),
        "/ud_parts?sort=api_key".to_owned(),
        "/ud_parts/new".to_owned(),
        format!("/ud_parts/{id}"),
        format!("/ud_parts/{id}/edit"),
    ] {
        let page = a.ok(&uri).await;
        for hidden in ["KEY-VALUE", "MARK-VALUE", "api_key", "shelf_mark"] {
            // The sidebar has the framework's own `rustango_api_keys`.
            let page = page
                .replace("rustango_api_key", "")
                .replace("sort=api_key", "");
            assert!(!page.contains(hidden), "{hidden} on {uri}: {page}");
        }
    }
    // A search or a filter on one tells nothing.
    assert!(!a.ok("/ud_parts?q=KEY-VAL").await.contains("s1<"));
    assert!(a.ok("/ud_parts?api_key=wrong").await.contains("s1"));

    let sent = "sku=s1&qty=2&api_key=STOLEN&shelf_mark=STOLEN";
    a.post(&format!("/ud_parts/{id}"), sent).await.saved();
    a.post("/ud_parts", "sku=s2&qty=1&api_key=STOLEN&shelf_mark=STOLEN")
        .await
        .saved();
    let now = rows(&pool, PARTS).await;
    assert_eq!(now[0]["qty"], json!(2));
    assert_eq!(
        (&now[0]["api_key"], &now[0]["shelf_mark"]),
        (&json!("KEY-VALUE"), &json!("MARK-VALUE"))
    );
    assert_eq!(
        (&now[1]["api_key"], &now[1]["shelf_mark"]),
        (&Value::Null, &Value::Null)
    );

    let of = AuditFilter::default().with_entity_table(Some(PARTS.to_owned()));
    let log = audit::list(&pool, &of, 100, 0).await.unwrap();
    assert_eq!(log.len(), 2);
    for e in log {
        let changes = e.changes.to_string();
        assert!(
            !changes.contains("VALUE") && !changes.contains("STOLEN"),
            "{changes}"
        );
    }
}

/// Every link of the side menu.
fn menu(page: &str) -> Vec<&str> {
    let links = page.split("<a class=\"nav-item\"").skip(1);
    links.filter_map(|l| l.split("</a>").next()).collect()
}

/// The tables a user may view are in the side menu, under "Data".
async fn the_side_menu_has_the_tables_one_may_open<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    let pool = tt.pool(Side::A).await.unwrap();
    let tables = editor(tt, Side::A).await;
    let more = table(
        "ud_more",
        vec![key(), column("city", FieldType::String, Some(9))],
    );
    fixture::make(&tables, more, "").await;
    let a = Site::open(tt, Side::A);
    for (uri, marked) in [
        ("/ud_parts", "ud_parts"),
        ("/ud_parts/new", "ud_parts"),
        ("/dyn_table", "dyn_table"),
    ] {
        let page = a.ok(uri).await;
        let nav = menu(&page);
        let has = |t: &str, label: &str| {
            let link = format!("/{t}\"");
            nav.iter().any(|l| l.contains(&link) && l.ends_with(label))
        };
        assert!(has("dyn_table", "Warehouse") && has("ud_parts", "Spare parts"));
        assert!(has("ud_more", "More"), "{nav:?}");
        assert!(!has("ud_only_b", ""), "{nav:?}");
        let current: Vec<_> = nav.iter().filter(|l| l.contains("aria-current")).collect();
        assert_eq!(current.len(), 1, "{nav:?}");
        assert!(current[0].contains(&format!("/{marked}\"")), "{current:?}");
        assert!(page.contains(">Data</h3>"), "{page}");
        // The way back to the page that lists them.
        let crumbs = page.split("aria-label=\"breadcrumb\"").nth(1).unwrap();
        let crumbs = crumbs.split("</nav>").next().unwrap();
        let back = crumbs.contains("/dyn_table\">Warehouse</a>");
        assert_eq!(back, marked == "ud_parts", "{uri}: {crumbs}");
    }
    // The home page has them as tiles, with "Add" for who may add.
    let home = a.ok("/").await;
    let tile = |page: &str| {
        let tiles = page.split("<div class=\"model-tile\">").skip(1);
        let mut tiles = tiles.filter_map(|t| t.split("</div>").next());
        tiles.find(|t| t.contains("Spare parts")).map(str::to_owned)
    };
    let own = tile(&home).unwrap_or_else(|| panic!("no tile: {home}"));
    assert!(own.contains("/ud_parts/new\""), "{own}");
    assert!(!home.contains("ud_only_b"));
    // Without the page "Warehouse": the one table, and no way to the others.
    let reader = person(tt, "reader", &["ud_parts.view"]).await;
    let page = reader.ok("/ud_parts").await;
    let nav = menu(&page);
    assert!(nav.iter().any(|l| l.contains("/ud_parts\"")), "{nav:?}");
    let own = tile(&reader.ok("/").await).expect("a tile");
    assert!(!own.contains("/new"), "{own}");
    assert!(!page.contains("dyn_table") && !page.contains("ud_more"));
    drop(pool);
}

/// `show_only` lists tables by name, so it hides runtime ones it leaves out.
async fn show_only_hides_a_table_it_does_not_name<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    let hidden = Site::showing(tt, Side::A, &["dyn_table"]);
    hidden.ok("/dyn_table").await;
    assert_eq!(hidden.get("/ud_parts").await.status, 404);
    Site::showing(tt, Side::A, &["ud_parts"])
        .ok("/ud_parts")
        .await;
}

/// Past the count cap the audit page names tables from the models: the
/// runtime ones must be among them.
async fn the_audit_filter_names_runtime_tables<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    let pool = tt.pool(Side::A).await.unwrap();
    let a = Site::capped(&pool);
    a.post("/ud_parts", "sku=one&qty=5").await.saved();
    a.post("/ud_parts", "sku=two&qty=5").await.saved();
    let page = a.ok("/__audit").await;
    assert!(page.contains("entity_table=ud_parts"), "{page}");
    assert!(!page.contains("entity_table=ud_only_b"), "{page}");
}

/// Each tenant's permission list has its own tables, once.
async fn permissions_are_listed_per_tenant<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    for (side, want) in [(Side::A, vec![PARTS]), (Side::B, vec!["ud_only_b", PARTS])] {
        let pool = tt.pool(side).await.unwrap();
        for _ in 0..2 {
            fixture::console().sync_permissions(&pool).await.unwrap();
        }
        let all = Permission::objects().fetch(&pool).await.unwrap();
        let mut got: Vec<String> = all
            .into_iter()
            .map(|p| p.codename)
            .filter(|c| c.starts_with("ud_"))
            .collect();
        got.sort();
        let want: Vec<String> = want
            .iter()
            .flat_map(|t| ["add", "change", "delete", "view"].map(|a| format!("{t}.{a}")))
            .collect();
        assert_eq!(got, want, "tenant {side:?}");
    }
}

const NEW_TABLE: &str = "label=Spare+wheels&c0_name=Size&c0_kind=number&c0_required=on\
    &c1_name=Made+by&c1_kind=text&c1_size=40&c2_name=&c2_kind=text&_save=1";

/// A user of tenant A with these codenames and the right to open the admin.
async fn person<DB: TenantDb>(tt: &TwoTenants<DB>, name: &str, codenames: &[&str]) -> Site {
    let user = tt
        .seed_users(Side::A, &[name], "some-password-1")
        .await
        .unwrap()
        .remove(0);
    let pool = tt.pool(Side::A).await.unwrap();
    let id = user.user_id().unwrap();
    for codename in ["auth.access_admin"].iter().chain(codenames) {
        set_user_perm(Grantor::System, id, codename, true, &pool)
            .await
            .unwrap();
    }
    Site::login(tt, Side::A, &user)
}

/// "Created" means it: the maker opens the table at once and adds a row,
/// and nobody else may.
async fn a_person_makes_a_table_and_adds_a_row<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    let pool = tt.pool(Side::A).await.unwrap();
    let maker = person(tt, "maker", &["dyn_table.view", "dyn_table.add"]).await;
    let other = person(tt, "other", &["dyn_table.view"]).await;

    assert!(maker.ok("/dyn_table").await.contains("/dyn_table/new"));
    let form = maker.ok("/dyn_table/new").await;
    assert!(form.contains(r#"name="c0_name""#), "{form}");
    // A button adds a line and keeps what was typed; nothing is made yet.
    let typed = NEW_TABLE.replace("&_save=1", "&_add_line=1");
    let more = maker.post("/dyn_table/new", &typed).await;
    assert_eq!(more.status, 200);
    assert!(
        more.body.contains(r#"name="c3_name""#) && more.body.contains("Spare wheels"),
        "{}",
        more.body
    );
    assert_eq!(maker.get("/ud_spare_wheels").await.status, 404);

    let made = maker.post("/dyn_table/new", NEW_TABLE).await;
    assert_eq!(made.status, 303, "{}", made.body);
    let shown = maker.ok(&made.location).await;
    assert!(
        shown.contains("Spare wheels") && shown.contains(r#"href="/admin/ud_spare_wheels/new""#),
        "{shown}"
    );
    maker
        .post("/ud_spare_wheels", "size=17&made_by=Ada")
        .await
        .saved();
    let row = &rows(&pool, "ud_spare_wheels").await[0];
    assert_eq!((&row["size"], &row["made_by"]), (&json!(17), &json!("Ada")));
    let id = &row["id"];
    for uri in [
        format!("/ud_spare_wheels/{id}"),
        format!("/ud_spare_wheels/{id}/delete"),
    ] {
        let sent = maker.post(&uri, "size=18&made_by=Ada").await;
        assert_eq!(sent.status, 303, "{uri}: {}", sent.body);
    }

    // To others there is no such table, and no way to make one.
    let list = other.ok("/dyn_table").await;
    assert!(!list.contains("Spare wheels") && !list.contains("/dyn_table/new"));
    assert_eq!(other.get(&made.location).await.status, 404);
    assert_eq!(other.get("/ud_spare_wheels").await.status, 404);
    assert_eq!(other.get("/dyn_table/new").await.status, 403);
    assert_eq!(other.post("/dyn_table/new", NEW_TABLE).await.status, 403);
    let b = Site::open(tt, Side::B);
    assert!(!b.ok("/dyn_table").await.contains("Spare wheels"));

    let log = audited(&pool, "dyn_table").await;
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0].0, "create");
    let history = editor(tt, Side::A)
        .await
        .history("ud_spare_wheels", 5)
        .await;
    assert_eq!(history.unwrap()[0].who, "maker");
}

/// Every codename of `table` a user, a role or the list still names.
async fn rights_of(pool: &Pool, table: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let users = UserPermission::objects().fetch(pool).await.unwrap();
    found.extend(users.into_iter().map(|r| format!("user {}", r.codename)));
    let roles = RolePermission::objects().fetch(pool).await.unwrap();
    found.extend(roles.into_iter().map(|r| format!("role {}", r.codename)));
    let list = Permission::objects().fetch(pool).await.unwrap();
    found.extend(list.into_iter().map(|r| format!("list {}", r.codename)));
    found.retain(|c| c.contains(&format!(" {table}.")));
    found.sort();
    found
}

/// A new table with the name of a dropped one opens to nobody who could open
/// the old one; a renamed table keeps its people.
async fn a_dropped_table_takes_its_rights<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    let pool = tt.pool(Side::A).await.unwrap();
    let tables = editor(tt, Side::A).await;
    let [parts, near, moved] =
        ["ud_parts", "ud_parts_old", "ud_moved"].map(|n| DynIdent::new(n).unwrap());
    let shape = |name| {
        table(
            name,
            vec![key(), column("city", FieldType::String, Some(9))],
        )
    };
    fixture::make(&tables, shape("ud_parts_old"), "").await;

    let clerk = person(tt, "clerk", &["ud_parts.view", "ud_parts.export"]).await;
    let near_right = person(tt, "near", &["ud_parts_old.view"]).await;
    let role = create_role("stock", "", &pool).await.unwrap();
    grant_role_perm(Grantor::System, role, "ud_parts.view", &pool)
        .await
        .unwrap();
    fixture::console().sync_permissions(&pool).await.unwrap();
    clerk.ok("/ud_parts").await;

    tables.rename_table(&parts, &moved).await.unwrap();
    assert_eq!(rights_of(&pool, "ud_parts").await, Vec::<String>::new());
    let held = rights_of(&pool, "ud_moved").await;
    for right in ["list", "role", "user"] {
        assert!(held.contains(&format!("{right} ud_moved.view")), "{held:?}");
    }
    clerk.ok("/ud_moved").await;
    let before = audited(&pool, "rustango_user_permissions").await.len();

    tables.drop_table(&moved, DataLoss::Allow).await.unwrap();
    assert_eq!(rights_of(&pool, "ud_moved").await, Vec::<String>::new());
    let log = audited(&pool, "rustango_user_permissions").await;
    let gone = log[before..].iter().filter(|e| e.0 == "delete").count();
    assert_eq!(gone, 2, "{log:?}");
    fixture::make(&tables, shape("ud_moved"), "").await;
    assert_eq!(clerk.get("/ud_moved").await.status, 404);

    // Given while the table was away: not carried over either.
    tables.drop_table(&moved, DataLoss::Allow).await.unwrap();
    let again = person(tt, "again", &["ud_moved.view"]).await;
    fixture::make(&tables, shape("ud_moved"), "").await;
    assert_eq!(again.get("/ud_moved").await.status, 404);

    // A name that only starts the same keeps its rights.
    near_right.ok(&format!("/{near}")).await;
}

/// The table is made, and the page says that its maker has no rights on it.
async fn a_failed_grant_is_told<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    let maker = person(tt, "maker", &["dyn_table.view", "dyn_table.add"]).await;
    let pool = tt.pool(Side::A).await.unwrap();
    let ddl = tt.pools().ddl_pool(tt.org(Side::A)).await.unwrap();
    drop_table(&ddl, Permission::SCHEMA.table).await;
    let role = create_role("stock", "", &pool).await.unwrap();
    let form = format!("{NEW_TABLE}&role_{role}=view");
    let made = maker.post("/dyn_table/new", &form).await;
    assert_eq!(made.status, 200, "{}", made.body);
    assert!(
        made.body.contains("the rights on it could not be saved")
            && made.body.contains("`ud_spare_wheels.view`"),
        "{}",
        made.body
    );
    let there = editor(tt, Side::A).await.get("ud_spare_wheels").await;
    assert!(there.is_ok(), "{there:?}");
    // The rights that came before the failed one are undone.
    let users = UserPermission::objects().fetch(&pool).await.unwrap();
    let roles = RolePermission::objects().fetch(&pool).await.unwrap();
    let mut held = users.iter().map(|r| &r.codename);
    assert!(!held.any(|c| c.starts_with("ud_spare_wheels.")));
    assert!(roles.is_empty(), "{roles:?}");
}

/// What the form refuses leaves no table and no row that says there is one.
async fn a_refused_table_leaves_nothing<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    let a = Site::open(tt, Side::A);
    let before = editor(tt, Side::A).await.list().await.unwrap().len();
    for (body, words) in [
        ("label=table1&_save=1", "has no columns"),
        (
            "label=table1&c0_name=&c0_kind=text&c1_name=&c1_kind=text&_save=1",
            "has no columns",
        ),
        (
            "label=&c0_name=typed_one&c0_kind=text",
            "Give the table a name",
        ),
        ("label=parts&c0_name=typed_one&c0_kind=text", "is taken"),
        (
            "label=table1&c0_name=typed_one&c0_kind=link",
            "choose the table",
        ),
        (
            "label=table1&c0_name=typed_one&c0_kind=text&c0_size=99999",
            "wrong length",
        ),
    ] {
        let page = a.post("/dyn_table/new", body).await;
        assert!(page.status == 422 || page.status == 409, "{}", page.status);
        assert!(
            page.body.contains("The table was not made.") && page.body.contains(words),
            "{words}: {}",
            page.body
        );
        if body.contains("typed_one") {
            assert!(page.body.contains(r#"value="typed_one""#), "{}", page.body);
        }
    }
    let after = editor(tt, Side::A).await.list().await.unwrap().len();
    assert_eq!(after, before);
    assert_eq!(a.get("/ud_table1").await.status, 404);
}

/// `page` less its one-time values: the style nonce and the form token.
fn without_nonce(page: &str) -> String {
    let mut page = page.to_owned();
    for start in ["nonce=\"", "name=\"_csrf\" value=\""] {
        let mut parts = page.split(start);
        let mut out = parts.next().unwrap_or_default().to_owned();
        out.extend(
            parts
                .filter_map(|p| p.split_once('"'))
                .map(|(_, rest)| rest),
        );
        page = out;
    }
    page
}

/// A link offers the ready tables; the row's form picks from the other's rows
/// and the list shows their names, for who may view that table.
/// Rows of other tables that go, or lose their link, with a deleted one: the
/// page that asks first tells of them, the delete needs the rights there, and
/// each has its audit entry.
async fn a_delete_asks_for_the_rights_behind_its_links<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    let pool = tt.pool(Side::A).await.unwrap();
    let tables = editor(tt, Side::A).await;
    let link = |column: &str, to: &str, on_delete| {
        let column = DynColumn::new(DynIdent::column(column).unwrap(), DynType::I64);
        let to = DynIdent::new(to.to_owned()).unwrap();
        column.nullable().references(to, on_delete)
    };
    for (name, label, column) in [
        (
            "ud_orders",
            "Orders",
            link("part_id", PARTS, DynOnDelete::Cascade),
        ),
        (
            "ud_lines",
            "Lines",
            link("order_id", "ud_orders", DynOnDelete::Cascade),
        ),
        (
            "ud_notes",
            "",
            link("order_id", "ud_orders", DynOnDelete::SetNull),
        ),
    ] {
        let id = DynColumn::id(DynIdent::column("id").unwrap());
        let spec = DynModelSpec::new(DynIdent::new(name).unwrap(), vec![id, column]);
        tables.create(&spec, label).await.unwrap();
    }
    for sku in ["one", "two", "alone"] {
        add(&pool, PARTS, json!({"sku": sku, "qty": 1})).await;
    }
    let ids: Vec<_> = rows(&pool, PARTS)
        .await
        .iter()
        .map(|r| r["id"].clone())
        .collect();
    for part in &ids[..2] {
        add(&pool, "ud_orders", json!({"part_id": part})).await;
    }
    for order in rows(&pool, "ud_orders").await {
        add(&pool, "ud_lines", json!({"order_id": order["id"]})).await;
        add(&pool, "ud_lines", json!({"order_id": order["id"]})).await;
        add(&pool, "ud_notes", json!({"order_id": order["id"]})).await;
    }
    let clerk = tt.seed_users(Side::A, &["clerk"], "clerk-password-1").await;
    let clerk = clerk.unwrap().remove(0);
    let grant = async |codename: &str| {
        let id = clerk.user_id().unwrap();
        let given = set_user_perm(Grantor::System, id, codename, true, &pool);
        given.await.unwrap();
    };
    for codename in ["auth.access_admin", "ud_parts.view", "ud_parts.delete"] {
        grant(codename).await;
    }
    let site = Site::login(tt, Side::A, &clerk);
    let one = format!("/ud_parts/{}/delete", ids[0]);
    let both = format!(
        "action=delete_selected&_selected={}&_selected={}",
        ids[0], ids[1]
    );
    for (right, table) in [
        ("ud_orders.delete", "ud_orders"),
        ("ud_lines.delete", "ud_lines"),
        ("ud_notes.change", "ud_notes"),
    ] {
        for (uri, body) in [(one.as_str(), ""), ("/ud_parts/__action", both.as_str())] {
            let page = site.post(uri, body).await;
            assert_eq!(page.status, 403, "{uri} without {right}: {}", page.body);
            assert!(page.body.contains(table), "{uri}: {}", page.body);
        }
        assert_eq!(rows(&pool, PARTS).await.len(), 3, "without {right}");
        grant(right).await;
    }
    // The page that asks first tells nothing of tables this user may not see.
    let ask = format!("{both}&_ask=1");
    let asked = site.post("/ud_parts/__action", &ask).await;
    assert!(
        asked
            .body
            .contains("Rows of a table that you may not see change or go too"),
        "{}",
        asked.body
    );
    for name in ["Orders", "Lines", "Notes"] {
        assert!(!asked.body.contains(name), "{name}: {}", asked.body);
        grant(&format!("ud_{}.view", name.to_lowercase())).await;
    }
    // A row that nothing links to needs no more.
    let alone = format!("/ud_parts/{}/delete", ids[2]);
    let few = person(tt, "few", &["ud_parts.view", "ud_parts.delete"]).await;
    few.post(&alone, "").await.saved();

    let asked = site
        .post("/ud_parts/__action", &format!("{both}&_ask=1"))
        .await;
    for line in [
        "2 rows of Orders are deleted too",
        "4 rows of Lines are deleted too",
        "2 rows of Notes lose their link",
    ] {
        assert!(asked.body.contains(line), "{line}: {}", asked.body);
    }
    // One row's own pages ask with the same words.
    grant("ud_parts.change").await;
    for page in ["", "/edit"] {
        let page = site.get(&format!("/ud_parts/{}{page}", ids[0])).await;
        assert_eq!(page.status, 200, "{}", page.location);
        for line in [
            "1 row of Orders is deleted too",
            "2 rows of Lines are deleted too",
            "1 row of Notes loses its link",
        ] {
            assert!(page.body.contains(line), "{line}: {}", page.body);
        }
    }
    site.post(&one, "").await.saved();
    let rest = format!("action=delete_selected&_selected={}", ids[1]);
    site.post("/ud_parts/__action", &rest).await.saved();
    for (table, left) in [("ud_orders", 0), ("ud_lines", 0), ("ud_notes", 2)] {
        assert_eq!(rows(&pool, table).await.len(), left, "{table}");
    }
    let ops = async |table: &str| {
        let log = audited(&pool, table).await;
        log.into_iter().map(|(op, _)| op).collect::<Vec<_>>()
    };
    assert_eq!(ops(PARTS).await, ["delete"; 3]);
    assert_eq!(ops("ud_orders").await, ["delete"; 2]);
    assert_eq!(ops("ud_lines").await, ["delete"; 4]);
    assert_eq!(ops("ud_notes").await, ["update"; 2]);
}

async fn a_new_table_links_to_another<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    let a = Site::open(tt, Side::A);
    let form = a.ok("/dyn_table/new").await;
    assert!(
        form.contains(r#"<option value="ud_parts">Spare parts"#),
        "{form}"
    );
    a.post("/ud_parts", "sku=one&qty=5").await.saved();
    a.post("/ud_parts", "sku=two&qty=5").await.saved();
    let body = "label=Orders&c0_name=Part&c0_kind=link&c0_target=ud_parts&c0_required=on";
    let made = a.post("/dyn_table/new", body).await;
    assert_eq!(made.status, 303, "{}", made.body);
    let page = a.ok(&made.location).await;
    assert!(
        page.contains("Link to <a href=\"/admin/dyn_table/"),
        "{page}"
    );
    let form = a.ok("/ud_orders/new").await;
    assert!(
        form.contains(r#"<option value="1""#) && form.contains(">one</option>"),
        "{form}"
    );
    a.post("/ud_orders", "part=1").await.saved();
    let list = a.ok("/ud_orders").await;
    assert!(
        list.contains(r#"href="/admin/ud_parts/1""#) && list.contains("one"),
        "{list}"
    );
    let found = a
        .ok("/ud_parts/__autocomplete?from=ud_orders.part&q=on")
        .await;
    assert!(found.contains("one"), "{found}");
    // Without a right to the parts: the plain number, and no name of a part.
    let clerk = person(tt, "clerk", &["ud_orders.view", "ud_orders.add"]).await;
    for uri in ["/ud_orders", "/ud_orders/1", "/ud_orders/new"] {
        let page = clerk.ok(uri).await;
        assert!(
            !page.contains(">one<") && !page.contains("ud_parts"),
            "{uri}: {page}"
        );
    }
    // The link is required, so they cannot add a row, whatever they type.
    let form = clerk.ok("/ud_orders/new").await;
    assert!(
        form.contains("you cannot add a row here") && form.contains("readonly"),
        "{form}"
    );
    let answers = ["1", "999", ""].map(|id| format!("part={id}"));
    let mut said = Vec::new();
    for body in &answers {
        let page = clerk.post("/ud_orders", body).await;
        assert!(page.body.contains("you cannot add a row here"), "{body}");
        said.push((page.status, without_nonce(&page.body)));
    }
    assert!(said.iter().all(|p| *p == said[0]), "one answer for all");
    // An edit keeps the link, and does not tell which part there is.
    let editor = person(tt, "editor", &["ud_orders.view", "ud_orders.change"]).await;
    let form = editor.ok("/ud_orders/1/edit").await;
    assert!(form.contains("you cannot change it"), "{form}");
    editor.post("/ud_orders/1", "part=1").await.saved();
    editor.post("/ud_orders/1", "").await.saved();
    let [there, missing] = [
        editor.post("/ud_orders/1", "part=2").await,
        editor.post("/ud_orders/1", "part=999").await,
    ];
    assert!(
        there.body.contains("so you cannot change it."),
        "{}",
        there.body
    );
    assert_eq!(there.status, missing.status);
    assert_eq!(without_nonce(&there.body), without_nonce(&missing.body));
    let pool = tt.pool(Side::A).await.unwrap();
    assert_eq!(rows(&pool, "ud_orders").await[0]["part"], json!(1));
    // Nor is a delete offered to who may not delete.
    assert!(!editor.ok("/ud_orders").await.contains("delete_selected"));
    assert!(a.ok("/ud_orders").await.contains("delete_selected"));
    let bad = a.post("/ud_orders", "part=999").await;
    assert_ne!(bad.status, 303, "{}", bad.body);
}

/// The spec's own types, so a new one is not left out by the fixture.
#[test]
fn the_fixture_marks_its_secret_column() {
    let spec = serde_json::to_value(spec_of(parts_a())).unwrap();
    let columns = spec["columns"].as_array().unwrap();
    let mark = columns.iter().find(|c| c["name"] == "shelf_mark").unwrap();
    assert_eq!(mark["secret"], json!(true));
    assert_eq!(
        columns[0]["ty"],
        serde_json::to_value(DynType::I64).unwrap()
    );
}

rustango::two_tenants_test! {
    scenarios: [
        the_list_sorts_searches_and_pages,
        rows_are_made_changed_and_deleted_with_an_audit_entry,
        an_edit_writes_only_what_changed,
        a_write_that_cannot_be_audited_is_undone,
        a_refused_form_comes_back_with_what_was_typed,
        a_user_needs_the_codename_of_each_page,
        a_tenant_sees_only_its_own_tables,
        a_table_may_change_or_go_between_two_requests,
        secret_columns_are_never_shown_or_written,
        the_side_menu_has_the_tables_one_may_open,
        show_only_hides_a_table_it_does_not_name,
        the_audit_filter_names_runtime_tables,
        permissions_are_listed_per_tenant,
        a_person_makes_a_table_and_adds_a_row,
        a_refused_table_leaves_nothing,
        a_dropped_table_takes_its_rights,
        a_failed_grant_is_told,
        a_new_table_links_to_another,
        a_delete_asks_for_the_rights_behind_its_links,
    ],
}
