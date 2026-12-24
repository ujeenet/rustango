//! Runtime tables in the tenant admin's own pages, on two tenants: every
//! backend, and Postgres in both tenant modes.

#![cfg(all(feature = "console", feature = "tenancy"))]

#[path = "console_tri/fixture.rs"]
mod fixture;

use fixture::{column, key, live, spec_of, table, Site, TableSpec};
use rustango::auth::permissions::{set_user_perm, Grantor, Permission};
use rustango::core::{FieldType, ModelSchema};
use rustango::orm::audit::{self, AuditFilter, AuditLog};
use rustango::sql::{FetcherPool as _, Pool};
use rustango::tenancy::TenantDb;
use rustango::testkit::matrix::drop_table;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango_dynmodels::DynType;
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
    tt.create_tables(&[TableSpec::SCHEMA]).await.unwrap();
    make(tt, Side::A, parts_a(), "Spare parts").await;
    make(tt, Side::B, parts_b(), "").await;
    let only = table(
        "ud_only_b",
        vec![key(), column("city", FieldType::String, Some(40))],
    );
    make(tt, Side::B, only, "Only B").await;
}

use rustango::core::Model as _;

/// The table and its spec row.
async fn make<DB: TenantDb>(
    tt: &TwoTenants<DB>,
    side: Side,
    shape: &'static ModelSchema,
    label: &str,
) {
    let ddl = tt.pools().ddl_pool(tt.org(side)).await.unwrap();
    rustango::testkit::create_tables(&ddl, &[shape])
        .await
        .unwrap();
    let mut row = TableSpec::of(shape, label);
    row.insert(&tt.pool(side).await.unwrap()).await.unwrap();
}

/// The table made again as `shape`, its spec row changed to match.
async fn remake<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side, shape: &'static ModelSchema) {
    let ddl = tt.pools().ddl_pool(tt.org(side)).await.unwrap();
    drop_table(&ddl, shape.table).await;
    rustango::testkit::create_tables(&ddl, &[shape])
        .await
        .unwrap();
    let pool = tt.pool(side).await.unwrap();
    let rows = TableSpec::objects()
        .filter("name", shape.table)
        .fetch(&pool)
        .await;
    let mut row = rows.unwrap().remove(0);
    row.spec = spec_of(shape);
    row.version += 1;
    row.save(&pool).await.unwrap();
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

/// One entry for all runtime tables, marked on their pages too.
async fn the_sidebar_has_one_entry_for_all_tables<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    let a = Site::open(tt, Side::A);
    for uri in ["/ud_parts", "/ud_parts/new", "/radm_table_spec"] {
        let page = a.ok(uri).await;
        let nav: Vec<&str> = page
            .split("<a class=\"nav-item\"")
            .skip(1)
            .filter_map(|link| link.split("</a>").next())
            .collect();
        let entry = nav.iter().find(|l| l.contains("/radm_table_spec\""));
        let entry = entry.unwrap_or_else(|| panic!("no entry on {uri}: {nav:?}"));
        assert!(entry.ends_with("Tables"), "{entry}");
        assert!(
            entry.contains("aria-current"),
            "not marked on {uri}: {entry}"
        );
        assert!(!nav.iter().any(|l| l.contains("ud_parts")), "{nav:?}");
        let marked = nav.iter().filter(|l| l.contains("aria-current")).count();
        assert_eq!(marked, 1, "{nav:?}");
    }
}

/// `show_only` lists tables by name, so it hides runtime ones it leaves out.
async fn show_only_hides_a_table_it_does_not_name<DB: TenantDb>(tt: &TwoTenants<DB>) {
    stock(tt).await;
    let hidden = Site::showing(tt, Side::A, &["radm_table_spec"]);
    hidden.ok("/radm_table_spec").await;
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

/// The spec's own types, so a new one is not left out by the fixture.
#[test]
fn the_fixture_marks_its_secret_column() {
    let spec = spec_of(parts_a());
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
        a_write_that_cannot_be_audited_is_undone,
        a_refused_form_comes_back_with_what_was_typed,
        a_user_needs_the_codename_of_each_page,
        a_tenant_sees_only_its_own_tables,
        a_table_may_change_or_go_between_two_requests,
        secret_columns_are_never_shown_or_written,
        the_sidebar_has_one_entry_for_all_tables,
        show_only_hides_a_table_it_does_not_name,
        the_audit_filter_names_runtime_tables,
        permissions_are_listed_per_tenant,
    ],
}
