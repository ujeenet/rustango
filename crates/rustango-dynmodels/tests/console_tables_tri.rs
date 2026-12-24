//! The pages that change a table: who may, what they do, and that "Saved"
//! means the database has it. Two tenants, every backend.

#![cfg(all(feature = "console", feature = "tenancy"))]

#[path = "console_tri/fixture.rs"]
mod fixture;

use fixture::Site;
use rustango::auth::permissions::{
    create_role, set_user_perm, Grantor, RoleId, RolePermission, UserRole,
};
use rustango::core::Model as _;
use rustango::sql::{Auto, FetcherPool as _, Pool};
use rustango::tenancy::TenantDb;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango_dynmodels::{
    DynChange, DynColumn, DynIdent, DynModelSpec, DynState, DynTable, DynType, TableEditor,
};
use serde_json::json;

const ALL: [&str; 5] = [
    "auth.access_admin",
    "dyn_table.view",
    "dyn_table.add",
    "dyn_table.change",
    "dyn_table.delete",
];

struct Tenant {
    pool: Pool,
    tables: TableEditor,
}

async fn tenant<DB: TenantDb>(tt: &TwoTenants<DB>) -> Tenant {
    fixture::console();
    tt.create_tables(&[DynTable::SCHEMA, DynChange::SCHEMA])
        .await
        .unwrap();
    let tables = TableEditor::for_tenant(&fixture::rules(), tt.pools(), tt.org(Side::A)).await;
    Tenant {
        pool: tt.pool(Side::A).await.unwrap(),
        tables: tables.unwrap(),
    }
}

/// A user of tenant A with `codenames`, and their id.
async fn person<DB: TenantDb>(
    tt: &TwoTenants<DB>,
    pool: &Pool,
    name: &str,
    codenames: &[&str],
) -> (Site, i64) {
    let user = tt
        .seed_users(Side::A, &[name], "some-password-1")
        .await
        .unwrap()
        .remove(0);
    let id = user.user_id().unwrap();
    for codename in codenames {
        set_user_perm(Grantor::System, id, codename, true, pool)
            .await
            .unwrap();
    }
    (Site::login(tt, Side::A, &user), id.get())
}

async fn join(pool: &Pool, user: i64, role: RoleId) {
    let mut row = UserRole {
        id: Auto::default(),
        user_id: user,
        role_id: role.get(),
    };
    row.insert(pool).await.unwrap();
}

/// The page of the table a form made.
async fn make(site: &Site, form: &str) -> String {
    let made = site.post("/dyn_table/new", form).await;
    assert_eq!(made.status, 303, "{}", made.body);
    made.location.split('?').next().unwrap().to_owned()
}

/// `form` posted with the version the page has now.
async fn change(site: &Site, at: &str, path: &str, form: &str) -> fixture::Page {
    let shown = site.ok(at).await;
    let version = shown.split("<dt>Version</dt><dd>").nth(1).unwrap();
    let version = version.split('<').next().unwrap();
    site.post(
        &format!("{at}/{path}"),
        &format!("version={version}&{form}"),
    )
    .await
}

const CITIES: &str = "label=Cities&c0_name=Name&c0_kind=text&c0_size=40&c0_required=on";

async fn column_of(t: &Tenant, table: &str, column: &str) -> Option<DynColumn> {
    let spec = t.tables.get(table).await.unwrap().table_spec().unwrap();
    spec.column(column).cloned()
}

/// The maker chooses roles; later changes follow the rule of the permission
/// pages: only rights one has, never a role of one's own.
async fn roles_are_chosen_for_a_table<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let t = tenant(tt).await;
    let (maker, maker_id) = person(tt, &t.pool, "maker", &ALL).await;
    let (viewer, viewer_id) = person(tt, &t.pool, "viewer", &ALL[..2]).await;
    let (editor, editor_id) = person(tt, &t.pool, "editor", &ALL[..4]).await;
    let readers = create_role("readers", "", &t.pool).await.unwrap();
    let writers = create_role("writers", "", &t.pool).await.unwrap();
    join(&t.pool, viewer_id, readers).await;
    join(&t.pool, editor_id, writers).await;
    join(&t.pool, maker_id, writers).await;

    // Strict without a choice.
    let form = maker.ok("/dyn_table/new").await;
    assert!(form.contains("Who may see and edit this"), "{form}");
    let at = make(&maker, CITIES).await;
    for other in [&viewer, &editor] {
        assert_eq!(other.get("/ud_cities").await.status, 404);
        assert_eq!(other.get(&at).await.status, 404);
        assert!(!other.ok("/dyn_table").await.contains("Cities"));
    }

    let body =
        format!("label=Towns&c0_name=Name&c0_kind=text&role_{readers}=view&role_{writers}=edit");
    let at = make(&maker, &body).await;
    for other in [&viewer, &editor] {
        assert!(other.ok("/dyn_table").await.contains("Towns"));
        assert!(other.ok("/ud_towns").await.contains("Towns"));
    }
    assert_eq!(viewer.post("/ud_towns", "name=Rome").await.status, 403);
    editor.post("/ud_towns", "name=Rome").await.saved();
    assert_eq!(editor.post("/ud_towns/1/delete", "").await.status, 403);

    let share = format!("{at}/sharing");
    maker
        .post(&share, &format!("role_{readers}=none"))
        .await
        .saved();
    assert_eq!(viewer.get("/ud_towns").await.status, 404);
    // Their own role, and a right they lack.
    let own = maker.post(&share, &format!("role_{writers}=all")).await;
    assert_eq!(own.status, 403, "{}", own.body);
    assert_eq!(editor.post("/ud_towns/1/delete", "").await.status, 403);
    let more = editor.post(&share, &format!("role_{readers}=all")).await;
    assert_eq!(more.status, 403, "{}", more.body);
    // Not even the rights the editor has: nothing of a refused form is saved.
    assert_eq!(viewer.post("/ud_towns/1/delete", "").await.status, 404);
    // `dyn_table.view` changes nothing.
    let no = viewer.post(&share, &format!("role_{readers}=all")).await;
    assert_eq!(no.status, 403, "{}", no.body);
    let page = maker.ok(&at).await;
    assert!(page.contains("Your own role: ask a superuser"), "{page}");
}

/// One refused choice, and none of the form is saved.
async fn rights_are_saved_all_or_none<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let t = tenant(tt).await;
    let (maker, id) = person(tt, &t.pool, "maker", &ALL).await;
    let theirs = create_role("a team", "", &t.pool).await.unwrap();
    let own = create_role("b team", "", &t.pool).await.unwrap();
    join(&t.pool, id, own).await;
    let share = format!("{}/sharing", make(&maker, CITIES).await);
    let both = format!("role_{theirs}=view&role_{own}=view");
    let refused = maker.post(&share, &both).await;
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert!(refused.body.contains("No right was changed"));
    assert_eq!(held_by_roles(&t.pool).await, Vec::<String>::new());
    maker
        .post(&share, &format!("role_{theirs}=view"))
        .await
        .saved();
    assert_eq!(held_by_roles(&t.pool).await, ["ud_cities.view"]);
}

async fn held_by_roles(pool: &Pool) -> Vec<String> {
    let rows = RolePermission::objects().fetch(pool).await.unwrap();
    rows.into_iter().map(|r| r.codename).collect()
}

/// 200 roles are on a page and 50 tables in the side menu: both say so, and
/// link to the rest.
async fn a_long_list_says_it_is_cut<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let t = tenant(tt).await;
    let site = Site::open(tt, Side::A);
    let mut last = None;
    for n in 0..201 {
        let name = format!("team {n:03}");
        last = Some(create_role(&name, "", &t.pool).await.unwrap());
    }
    let last = format!("role_{}", last.unwrap());
    let form = site.ok("/dyn_table/new").await;
    assert!(
        form.contains("Roles 1 to 200 of 201 are here") && !form.contains(&last),
        "{form}"
    );
    let at = make(&site, CITIES).await;
    let first = site.ok(&at).await;
    let next = format!("/admin{at}?roles=2#sharing").replace("/admin/admin", "/admin");
    assert!(first.contains(&next) && !first.contains(&last), "{first}");
    let second = format!("{at}?roles=2");
    let shown = site.ok(&second).await;
    assert!(
        shown.contains("Roles 201 to 201 of 201") && shown.contains(&last),
        "{shown}"
    );
    let share = format!("{at}/sharing?roles=2");
    let saved = site.post(&share, &format!("{last}=view")).await;
    assert!(saved.location.ends_with("roles=2"), "{}", saved.location);
    saved.saved();
    assert_eq!(held_by_roles(&t.pool).await, ["ud_cities.view"]);

    // Only the names count here, so no table is behind these rows.
    let mut names = Vec::new();
    for n in 0..51 {
        let mut row = t.tables.get("ud_cities").await.unwrap();
        row.id = Auto::default();
        row.name = format!("ud_z{n:02}");
        row.label = format!("Zone {n:02}");
        row.insert(&t.pool).await.unwrap();
        names.push(format!("{}.view", row.name));
    }
    let page = site.ok("/__docs").await;
    assert!(
        page.contains("2 more: see all tables") && !page.contains("Zone 50"),
        "{page}"
    );
    assert!(site.ok("/dyn_table").await.contains("Zone 50"));
    // Without the page "Tables" there is no other way to the rest.
    let mut rights = vec!["auth.access_admin"];
    rights.extend(names.iter().map(String::as_str));
    let (clerk, _) = person(tt, &t.pool, "clerk", &rights).await;
    let page = clerk.ok("/__docs").await;
    assert!(
        page.contains("Zone 50") && !page.contains("see all tables"),
        "{page}"
    );
}

async fn columns_are_added_changed_and_dropped<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let t = tenant(tt).await;
    let (maker, _) = person(tt, &t.pool, "maker", &ALL).await;
    let at = make(&maker, CITIES).await;
    maker.post("/ud_cities", "name=Rome").await.saved();

    maker.ok(&format!("{at}/new-column")).await;
    let line = "name=State&kind=text&size=20&choices=open%2C+closed&default=open&required=on";
    change(&maker, &at, "new-column", line).await.saved();
    let c = column_of(&t, "ud_cities", "state").await.unwrap();
    assert_eq!((c.choices.len(), c.nullable), (2, false));
    let form = maker.ok("/ud_cities/new").await;
    assert!(form.contains(">closed</option>"), "{form}");
    assert!(maker.ok("/ud_cities").await.contains("open"));
    // The list counts what the table's page lists: the key, the name, the state.
    let list = maker.ok("/dyn_table").await;
    assert!(
        list.contains(r#"<td data-label="Columns">3</td>"#),
        "{list}"
    );
    let page = maker.ok(&at).await;
    let count = r#"Columns <span class="count-badge">3</span>"#;
    assert!(page.contains(count), "{page}");

    // A required column without a default does not fit the rows there are.
    let bad = change(&maker, &at, "new-column", "name=Zip&kind=text&required=on").await;
    assert_eq!(bad.status, 422, "{}", bad.body);
    assert!(
        bad.body.contains(r#"value="Zip""#) && !bad.body.contains("nullable"),
        "{}",
        bad.body
    );

    // Shorter can cut: asked first, then done.
    let page = format!("{at}/column/name");
    assert!(maker.ok(&page).await.contains(r#"value="40""#));
    let less = "kind=text&size=10&required=on";
    let asked = change(&maker, &at, "column/name", less).await;
    assert_eq!(asked.status, 409, "{}", asked.body);
    assert!(asked.body.contains(r#"name="lose""#), "{}", asked.body);
    let size = |c: Option<DynColumn>| c.unwrap().max_length;
    assert_eq!(size(column_of(&t, "ud_cities", "name").await), Some(40));
    change(&maker, &at, "column/name", &format!("{less}&lose=1"))
        .await
        .saved();
    assert_eq!(size(column_of(&t, "ud_cities", "name").await), Some(10));

    change(&maker, &at, "column/name/rename", "name=Full+name")
        .await
        .saved();
    assert!(maker.ok("/ud_cities").await.contains("Rome"));
    // Typed on an old page: someone else changed the table since.
    let old = format!("{at}/column/state/drop");
    let stale = maker.post(&old, "version=1&sure=1").await;
    assert_eq!(stale.status, 409, "{}", stale.body);
    let unsure = change(&maker, &at, "column/state/drop", "").await;
    assert_eq!(unsure.status, 422, "{}", unsure.body);
    assert!(column_of(&t, "ud_cities", "state").await.is_some());
    change(&maker, &at, "column/state/drop", "sure=1")
        .await
        .saved();
    assert!(column_of(&t, "ud_cities", "state").await.is_none());
    for gone in ["state", "id"] {
        assert_eq!(maker.get(&format!("{at}/column/{gone}")).await.status, 404);
    }

    let page = maker.ok(&at).await;
    for said in [
        "Made the table",
        "Added the column state",
        "Renamed the column name to full_name",
        "Dropped the column state",
    ] {
        assert!(page.contains(said), "{said}: {page}");
    }
    let log = maker.get("/audit?entity_table=dyn_table").await;
    assert!(log.status == 403 || log.body.contains("Dropped the column state"));
}

async fn a_table_is_renamed_and_dropped<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let t = tenant(tt).await;
    let (maker, _) = person(tt, &t.pool, "maker", &ALL).await;
    let at = make(&maker, CITIES).await;
    maker.post("/ud_cities", "name=Rome").await.saved();
    let link = "label=People&c0_name=City&c0_kind=link&c0_target=ud_cities";
    let people = make(&maker, link).await;

    // The address changes; the rows, the rights and the history come along.
    change(&maker, &at, "rename", "label=Big+towns&name=towns")
        .await
        .saved();
    assert_eq!(maker.get("/ud_cities").await.status, 404);
    assert!(maker.ok("/ud_towns").await.contains("Rome"));
    let page = maker.ok(&at).await;
    assert!(
        page.contains("Big towns") && page.contains("Made the table"),
        "{page}"
    );

    // In use: the page names what is in the way, and offers no button.
    let drop = maker.ok(&format!("{at}/drop")).await;
    assert!(
        drop.contains("People") && !drop.contains(r#"name="sure""#),
        "{drop}"
    );
    let refused = change(&maker, &at, "drop", "sure=1").await;
    assert_eq!(refused.status, 409, "{}", refused.body);
    maker.ok("/ud_towns").await;
    change(&maker, &people, "drop", "sure=1").await.saved();

    let drop = maker.ok(&format!("{at}/drop")).await;
    assert!(drop.contains("its 1 row"), "{drop}");
    let unsure = change(&maker, &at, "drop", "").await;
    assert_eq!(unsure.status, 422, "{}", unsure.body);

    // The right to drop tables is not enough: the rows go too.
    let (other, _) = person(
        tt,
        &t.pool,
        "other",
        &[&ALL[..], &["ud_towns.view"]].concat(),
    )
    .await;
    assert_eq!(other.get(&format!("{at}/drop")).await.status, 403);
    let refused = change(&other, &at, "drop", "sure=1").await;
    assert_eq!(refused.status, 403, "{}", refused.body);
    maker.ok("/ud_towns").await;

    change(&maker, &at, "drop", "sure=1").await.saved();
    assert_eq!(maker.get("/ud_towns").await.status, 404);
    assert!(!maker.ok("/dyn_table").await.contains("Big towns"));
}

/// `name` as a server that stopped in the middle leaves it.
async fn half_done(t: &Tenant, name: &str, new: Option<&DynModelSpec>, step: serde_json::Value) {
    let mut row = t.tables.get(name).await.unwrap();
    let old = row.table_spec().unwrap();
    row.state = DynState::Pending;
    row.pending = Some(json!({ "who": "maker", "old": old, "new": new, "steps": [step] }));
    row.save(&t.pool).await.unwrap();
}

async fn an_unfinished_change_is_finished_or_taken_back<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let t = tenant(tt).await;
    let (maker, _) = person(tt, &t.pool, "maker", &ALL).await;
    let at = make(&maker, CITIES).await;
    let (reader, _) = person(
        tt,
        &t.pool,
        "reader",
        &["auth.access_admin", "dyn_table.view", "ud_cities.view"],
    )
    .await;
    let mut more = t
        .tables
        .get("ud_cities")
        .await
        .unwrap()
        .table_spec()
        .unwrap();
    let mut zip = DynColumn::new(DynIdent::column("zip").unwrap(), DynType::I64);
    zip.nullable = true;
    more.columns.push(zip);
    let step = json!({ "add_column": "zip" });

    for (button, has_it) in [("undo", false), ("finish", true)] {
        half_done(&t, "ud_cities", Some(&more), step.clone()).await;
        let page = maker.ok(&at).await;
        assert!(
            page.contains("not finished") && page.contains("Try again"),
            "{page}"
        );
        // The rows are read in the old shape meanwhile.
        maker.ok("/ud_cities").await;
        let closed = maker.get(&format!("{at}/new-column")).await;
        assert_eq!(closed.status, 409, "{}", closed.body);
        let no = reader.post(&format!("{at}/{button}"), "").await;
        assert_eq!(no.status, 403, "{}", no.body);
        maker.post(&format!("{at}/{button}"), "").await.saved();
        maker.ok("/ud_cities").await;
        assert_eq!(column_of(&t, "ud_cities", "zip").await.is_some(), has_it);
    }
    half_done(&t, "ud_cities", None, json!("drop_table")).await;
    maker.post(&format!("{at}/finish"), "").await.saved();
    assert_eq!(maker.get(&at).await.status, 404);
}

async fn indexes_rules_and_links_are_made<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let t = tenant(tt).await;
    let (maker, _) = person(tt, &t.pool, "maker", &ALL).await;
    let at = make(
        &maker,
        "label=Orders&c0_name=Code&c0_kind=text&c0_size=20&c1_name=Price&c1_kind=decimal&c2_name=Paid&c2_kind=decimal",
    )
    .await;
    for form in ["new-index", "new-rule"] {
        maker.ok(&format!("{at}/{form}")).await;
    }
    change(&maker, &at, "new-index", "column=code&column=&unique=on")
        .await
        .saved();
    maker
        .post("/ud_orders", "code=a&price=5&paid=1")
        .await
        .saved();
    let twice = maker.post("/ud_orders", "code=a&price=5&paid=1").await;
    assert_ne!(twice.status, 303, "{}", twice.body);
    let none = change(&maker, &at, "new-index", "column=").await;
    assert_eq!(none.status, 422, "{}", none.body);

    let rule = "name=Not+too+much&a_column=paid&a_op=lte&a_other=price&join=and\
                &b_column=price&b_op=gte&b_value=0";
    change(&maker, &at, "new-rule", rule).await.saved();
    let page = maker.ok(&at).await;
    assert!(
        page.contains("paid is at most price and price is at least 0"),
        "{page}"
    );
    let broken = maker.post("/ud_orders", "code=b&price=5&paid=9").await;
    assert_ne!(broken.status, 303, "{}", broken.body);
    // The rows there are must fit.
    let late = "name=Dear&a_column=price&a_op=gt&a_value=100";
    let late = change(&maker, &at, "new-rule", late).await;
    assert_eq!(late.status, 422, "{}", late.body);
    assert!(late.body.contains(r#"value="Dear""#), "{}", late.body);
    maker.ok("/ud_orders").await;

    let spec = t
        .tables
        .get("ud_orders")
        .await
        .unwrap()
        .table_spec()
        .unwrap();
    let (index, check) = (&spec.indexes[0].name, &spec.checks[0].name);
    // In use: the column cannot go before them.
    let used = maker.ok(&format!("{at}/column/code/drop")).await;
    assert!(
        used.contains(&format!("index {index}")) && !used.contains(r#"name="sure""#),
        "{used}"
    );
    for part in [format!("index/{index}"), format!("rule/{check}")] {
        maker.post(&format!("{at}/{part}/drop"), "").await.saved();
        let again = maker.post(&format!("{at}/{part}/drop"), "").await;
        assert_eq!(again.status, 404, "{}", again.body);
    }
    maker
        .post("/ud_orders", "code=a&price=5&paid=9")
        .await
        .saved();

    make(&maker, CITIES).await;
    maker.post("/ud_cities", "name=Rome").await.saved();
    maker.ok("/dyn_table/new-link").await;
    let one = maker
        .post("/dyn_table/new-link", "label=Trips&left=ud_orders")
        .await;
    assert_eq!(one.status, 422, "{}", one.body);
    let both = "label=Trips&left=ud_orders&right=ud_cities";
    let made = maker.post("/dyn_table/new-link", both).await;
    assert_eq!(made.status, 303, "{}", made.body);
    maker
        .post("/ud_trips", "orders_id=1&cities_id=1")
        .await
        .saved();
    assert!(maker.ok("/ud_trips").await.contains("Rome"));
}

/// No page tells of a secret column, not even that there is one.
async fn a_secret_column_is_on_no_page<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let t = tenant(tt).await;
    let id = DynColumn::id(DynIdent::column("id").unwrap());
    let city = DynColumn::new(DynIdent::column("city").unwrap(), DynType::String).max_length(20);
    let mark = DynColumn::new(DynIdent::column("mark").unwrap(), DynType::String);
    let mark = mark.max_length(20).nullable().secret();
    let name = DynIdent::new("ud_safe").unwrap();
    let index = DynIdent::new("ud_safe_mark_idx").unwrap();
    let index = rustango_dynmodels::DynIndex::new(index, vec![DynIdent::column("mark").unwrap()]);
    let spec = DynModelSpec::new(name.clone(), vec![id, city]);
    t.tables.create(&spec, "Safe").await.unwrap();
    t.tables.add_column(&name, mark).await.unwrap();
    t.tables.add_index(&name, index).await.unwrap();

    let a = Site::open(tt, Side::A);
    let row = t.tables.get("ud_safe").await.unwrap();
    let at = format!("/dyn_table/{}", row.id.get().unwrap());
    for page in ["", "/new-index", "/new-rule", "/drop", "/new-column"] {
        let page = a.ok(&format!("{at}{page}")).await;
        // `<mark>` and the like are the page's own.
        let told = page.contains(">mark<") || page.contains("_mark") || page.contains("mark ");
        assert!(!told, "{page}");
    }
    for uri in ["column/mark", "column/mark/drop"] {
        assert_eq!(a.get(&format!("{at}/{uri}")).await.status, 404);
    }
    let index = a
        .post(&format!("{at}/index/ud_safe_mark_idx/drop"), "")
        .await;
    assert_eq!(index.status, 404, "{}", index.body);
    for (path, form) in [
        ("new-index", "column=mark"),
        ("new-rule", "name=x&a_column=mark&a_op=filled"),
    ] {
        let page = change(&a, &at, path, form).await;
        assert_eq!(page.status, 422, "{}", page.body);
    }
}

rustango::two_tenants_test! {
    scenarios: [
        roles_are_chosen_for_a_table,
        rights_are_saved_all_or_none,
        a_long_list_says_it_is_cut,
        columns_are_added_changed_and_dropped,
        a_table_is_renamed_and_dropped,
        an_unfinished_change_is_finished_or_taken_back,
        indexes_rules_and_links_are_made,
        a_secret_column_is_on_no_page,
    ],
}
