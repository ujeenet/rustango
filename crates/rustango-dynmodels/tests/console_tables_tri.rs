//! The pages that change a table: who may, what they do, and that "Saved"
//! means the database has it. Two tenants, every backend.

#![cfg(all(feature = "console", feature = "tenancy"))]

#[path = "console_tri/fixture.rs"]
mod fixture;

use fixture::Site;
use rustango::auth::permissions::{
    create_role, set_user_perm, Grantor, RoleId, RolePermission, UserRole,
};
use rustango::auth::UserId;
use rustango::orm::audit::{self, AuditFilter};
use rustango::sql::{raw_execute_pool, Auto, DialectKind, FetcherPool as _, Pool};
use rustango::tenancy::TenantDb;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango_dynmodels::{
    DataLoss, DynCheck, DynColumn, DynIdent, DynModelSpec, DynState, DynType, TableEditor,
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
    tt.create_tables(&fixture::own_tables()).await.unwrap();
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
    // Without the page "Warehouse" there is no other way to the rest.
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
    let line = "name=State&kind=text&size=20&choices=open%0D%0Aclosed&default=open&required=on";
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

/// A choice may hold a comma; the form of a new table takes the choices too.
async fn a_choice_may_hold_a_comma<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let t = tenant(tt).await;
    let (maker, _) = person(tt, &t.pool, "maker", &ALL).await;
    let form = maker.ok("/dyn_table/new").await;
    assert!(form.contains("name=\"c0_choices\""), "{form}");
    let new =
        "label=Bills&c0_name=Status&c0_kind=text&c0_choices=Paid%2C+in+part%0D%0APaid&_save=1";
    let at = make(&maker, new).await;
    let choices = || async { column_of(&t, "ud_bills", "status").await.unwrap().choices };
    assert_eq!(choices().await, ["Paid, in part", "Paid"]);
    let form = maker.ok(&format!("{at}/column/status")).await;
    assert!(form.contains(">Paid, in part\nPaid</textarea>"), "{form}");
    // Saved as it is: nothing changes, not even the version.
    let version = t.tables.get("ud_bills").await.unwrap().version;
    let same = "kind=text&size=200&choices=Paid%2C+in+part%0D%0APaid";
    change(&maker, &at, "column/status", same).await.saved();
    assert_eq!(choices().await, ["Paid, in part", "Paid"]);
    assert_eq!(t.tables.get("ud_bills").await.unwrap().version, version);
    maker
        .post("/ud_bills", "status=Paid%2C+in+part")
        .await
        .saved();
    // One more, and the old one stays whole.
    let more = "kind=text&size=200&choices=Paid%2C+in+part%0D%0APaid%0D%0ASent";
    change(&maker, &at, "column/status", more).await.saved();
    assert_eq!(choices().await, ["Paid, in part", "Paid", "Sent"]);
    // Typed for a number, they are shown again with the reason.
    let bad = maker
        .post("/dyn_table/new", &new.replace("kind=text", "kind=number"))
        .await;
    assert_eq!(bad.status, 422);
    assert!(
        bad.body.contains("only a text has choices") && bad.body.contains("Paid, in part"),
        "{}",
        bad.body
    );
}

/// The entry is saved with the end of the change: without it the change is
/// unfinished, and finishing it writes the entry.
async fn a_change_ends_with_its_audit_entry<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let t = tenant(tt).await;
    let (maker, _) = person(tt, &t.pool, "maker", &ALL).await;
    let at = make(&maker, CITIES).await;
    let ddl = tt.pools().ddl_pool(tt.org(Side::A)).await.unwrap();
    // A schema tenant without the table refuses the change before it starts.
    let rename = async |from: &str, to: &str| {
        let sql = format!("ALTER TABLE rustango_audit_log RENAME COLUMN {from} TO {to}");
        raw_execute_pool(&sql, Vec::new(), &ddl).await.unwrap();
    };
    rename("changes", "gone").await;
    let refused = change(&maker, &at, "new-column", "name=State&kind=text&size=20").await;
    assert_ne!(refused.status, 303, "{}", refused.body);
    let row = t.tables.get("ud_cities").await.unwrap();
    assert_eq!(row.state, DynState::Pending, "{}", refused.body);
    rename("gone", "changes").await;
    maker.post(&format!("{at}/finish"), "").await.saved();
    assert!(column_of(&t, "ud_cities", "state").await.is_some());
    let name = "label=Big+cities&name=cities";
    change(&maker, &at, "rename", name).await.saved();
    let of = AuditFilter::default().with_entity_table(Some("dyn_table".to_owned()));
    let log = audit::list(&t.pool, &of, 100, 0).await.unwrap();
    let mut said: Vec<_> = log.iter().map(|e| e.changes["change"].clone()).collect();
    said.reverse();
    let want = [
        "Made the table",
        "Added the column state",
        "Called it Big cities",
    ];
    assert_eq!(said, want);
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

/// A half-done change that loses data needs the right to delete rows, also to
/// go on with it.
async fn a_losing_change_is_not_finished_by_anyone<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let t = tenant(tt).await;
    let (maker, _) = person(tt, &t.pool, "maker", &ALL).await;
    let at = make(&maker, CITIES).await;
    let editor = [
        "auth.access_admin",
        "dyn_table.view",
        "dyn_table.change",
        "ud_cities.view",
        "ud_cities.change",
    ];
    let (editor, _) = person(tt, &t.pool, "editor", &editor).await;
    let old = t.tables.get("ud_cities").await.unwrap();
    let mut shorter = old.table_spec().unwrap();
    let mut longer = shorter.clone();
    let name = |spec: &mut DynModelSpec, n| {
        let c = spec.columns.iter_mut().find(|c| c.name.as_str() == "name");
        c.unwrap().max_length = Some(n);
    };
    name(&mut shorter, 5);
    name(&mut longer, 80);
    let step = json!({ "change_type": "name" });
    half_done(&t, "ud_cities", Some(&shorter), step.clone()).await;
    assert!(!editor.ok(&at).await.contains("Try again"));
    let no = editor.post(&format!("{at}/finish"), "").await;
    assert_eq!(no.status, 403, "{}", no.body);
    maker.post(&format!("{at}/undo"), "").await.saved();
    half_done(&t, "ud_cities", Some(&longer), step).await;
    editor.post(&format!("{at}/finish"), "").await.saved();
    let name = column_of(&t, "ud_cities", "name").await.unwrap();
    assert_eq!(name.max_length, Some(80));
}

/// Roles, and who got which right, are for those who may change that or read
/// the audit log.
async fn a_reader_of_a_table_sees_no_roles<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let t = tenant(tt).await;
    let (maker, _) = person(tt, &t.pool, "maker", &ALL).await;
    let at = make(&maker, CITIES).await;
    let team = create_role("Readers", "", &t.pool).await.unwrap();
    let share = format!("{at}/sharing");
    let given = maker.post(&share, &format!("role_{team}=view")).await;
    given.saved();
    let reader = ["auth.access_admin", "dyn_table.view", "ud_cities.view"];
    let (reader, _) = person(tt, &t.pool, "reader", &reader).await;
    let page = reader.ok(&at).await;
    assert!(!page.contains("Readers"), "{page}");
    assert!(page.contains("Made the table"), "{page}");
    assert!(maker.ok(&at).await.contains("Readers may now see rows"));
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

/// The names a form made follow a rename, so the old name is free for a new
/// table with the same parts.
/// The page of a table changed by hand names an open column, never a secret one.
async fn a_drift_of_a_secret_column_has_no_name<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let t = tenant(tt).await;
    let (maker, _) = person(tt, &t.pool, "maker", &ALL).await;
    make(&maker, CITIES).await;
    for (secret, named) in [(true, false), (false, true)] {
        let mut row = t.tables.get("ud_cities").await.unwrap();
        let mut spec = row.table_spec().unwrap();
        spec.columns.retain(|c| c.name.as_str() != "vault_no");
        let mut c = DynColumn::new(DynIdent::column("vault_no").unwrap(), DynType::I64);
        c.nullable = true;
        c.secret = secret;
        spec.columns.push(c);
        row.spec = serde_json::to_value(&spec).unwrap();
        row.save(&t.pool).await.unwrap();
        let page = maker.get("/ud_cities").await;
        assert_eq!(page.status, 409, "{}", page.body);
        assert_eq!(page.body.contains("vault_no"), named, "{}", page.body);
    }
}

async fn a_new_table_may_have_an_old_name_and_its_parts<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let t = tenant(tt).await;
    let site = Site::open(tt, Side::A);
    let orders = "label=Orders&c0_name=Code&c0_kind=text&c0_size=20&c1_name=Price&c1_kind=decimal";
    let rule = "name=Price+is+fine&a_column=price&a_op=gte&a_value=0";
    for name in ["old", "older", ""] {
        let at = make(&site, orders).await;
        change(&site, &at, "new-index", "column=code&unique=on")
            .await
            .saved();
        change(&site, &at, "new-rule", rule).await.saved();
        if name.is_empty() {
            break;
        }
        let form = format!("label={name}&name={name}");
        change(&site, &at, "rename", &form).await.saved();
        let page = site.ok(&at).await;
        let said = format!("Renamed the table to ud_{name}");
        assert!(page.contains(&said), "{page}");
        // The person asked for one thing, so the history says one.
        assert!(!page.contains("Dropped the index"), "{page}");
        let spec = t.tables.get(&format!("ud_{name}")).await.unwrap();
        let spec = spec.table_spec().unwrap();
        let named = (spec.indexes[0].name.as_str(), spec.checks[0].name.as_str());
        let want = [
            format!("ud_{name}_code_idx"),
            format!("ud_{name}_price_is_fine"),
        ];
        assert_eq!([named.0, named.1], want.each_ref().map(String::as_str));
    }
}

/// A refused rule says which one, in the admin; never what the driver said.
async fn a_broken_rule_is_named<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let t = tenant(tt).await;
    let site = Site::open(tt, Side::A);
    let orders = "label=Orders&c0_name=Code&c0_kind=text&c0_size=20&c1_name=Price&c1_kind=number";
    let at = make(&site, orders).await;
    let rule = "name=Price+is+not+negative&a_column=price&a_op=gte&a_value=0";
    change(&site, &at, "new-rule", rule).await.saved();
    // One a developer named.
    let says = rustango_dynmodels::DynCondition::parse("price < 100").unwrap();
    let check = DynCheck::new(DynIdent::new("ud_orders_low").unwrap(), says);
    let old = t.tables.get("ud_orders").await.unwrap();
    let old = old.table_spec().unwrap();
    let new = old.clone().check(check);
    t.tables.apply(&old, &new, DataLoss::Refuse).await.unwrap();
    site.post("/ud_orders", "code=a&price=5").await.saved();
    for (uri, price, says) in [
        (
            "/ud_orders",
            -1,
            "&quot;Price is not negative&quot; (price &gt;= 0)",
        ),
        (
            "/ud_orders/1",
            -1,
            "&quot;Price is not negative&quot; (price &gt;= 0)",
        ),
        ("/ud_orders", 100, "This breaks the rule price &lt; 100."),
    ] {
        let page = site.post(uri, &format!("code=b&price={price}")).await;
        assert_ne!(page.status, 303, "{}", page.body);
        let shown = page.body.replace("&#x27;", "'");
        assert!(shown.contains(says), "{uri} {price}: {shown}");
        assert!(shown.contains("Your changes were not saved."), "{shown}");
        for not in ["onstraint", "ud_orders_"] {
            assert!(!shown.contains(not), "{not}: {shown}");
        }
    }
}

/// A validator that code gave a column is asked by the form of a row, and
/// stays when a person changes the column.
async fn a_form_asks_the_validators<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let t = tenant(tt).await;
    let site = Site::open(tt, Side::A);
    let at = make(&site, "label=People&c0_name=Mail&c0_kind=text&c0_size=40").await;
    let old = t.tables.get("ud_people").await.unwrap();
    let old = old.table_spec().unwrap();
    let mut new = old.clone();
    new.columns[1].validators = vec!["email".to_owned()];
    t.tables.apply(&old, &new, DataLoss::Refuse).await.unwrap();
    let line = "kind=text&size=60";
    change(&site, &at, "column/mail", line).await.saved();
    let mail = column_of(&t, "ud_people", "mail").await.unwrap();
    assert_eq!((mail.max_length, mail.validators.len()), (Some(60), 1));

    site.post("/ud_people", "mail=a%40b.co").await.saved();
    for uri in ["/ud_people", "/ud_people/1"] {
        let page = site.post(uri, "mail=nobody").await;
        assert_ne!(page.status, 303, "{}", page.body);
        let body = &page.body;
        assert!(body.contains("Your changes were not saved."), "{body}");
        assert!(body.contains("value=\"nobody\""), "{body}");
    }
    let model = fixture::live(&t.pool, "ud_people").await;
    let count = model.objects().filter("mail", "a@b.co").count(&t.pool);
    assert_eq!(count.await.unwrap(), 1);
}

/// The card "History" also tells who was let in and by whom, once, and not
/// what is told of another table with the name.
async fn the_history_tells_who_may_see_a_table<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let t = tenant(tt).await;
    let (maker, _) = person(tt, &t.pool, "maker", &ALL).await;
    let team = create_role("Readers", "", &t.pool).await.unwrap();
    // An earlier table with this name.
    let first = make(&maker, CITIES).await;
    maker
        .post(&format!("{first}/sharing"), &format!("role_{team}=all"))
        .await
        .saved();
    change(&maker, &first, "drop", "sure=1").await.saved();

    let at = make(&maker, CITIES).await;
    let page = maker.ok(&at).await;
    assert!(
        page.contains("maker may now see, add, change and delete rows"),
        "{page}"
    );
    assert!(!page.contains("Readers may"), "another table's: {page}");

    let share = format!("{at}/sharing");
    for (choice, says) in [
        ("edit", "Readers may now see, add and change rows"),
        ("view", "Readers may no longer add and change rows"),
    ] {
        maker
            .post(&share, &format!("role_{team}={choice}"))
            .await
            .saved();
        let page = maker.ok(&at).await;
        let told = page.split(says).collect::<Vec<_>>();
        assert_eq!(told.len(), 2, "{says}: {page}");
        let by = told[1].split("</li>").next().unwrap();
        assert!(by.contains("maker, 20"), "{by}");
    }

    // They come along with a new name, and the move itself is no news.
    change(&maker, &at, "rename", "label=Towns&name=towns")
        .await
        .saved();
    let page = maker.ok(&at).await;
    assert_eq!(page.matches("Readers may").count(), 2, "{page}");
    let (_, clerk) = person(tt, &t.pool, "clerk", &["ud_towns.view"]).await;
    let clerk = UserId::new(clerk);
    let codename = "ud_towns.view";
    let no = set_user_perm(Grantor::System, clerk, codename, false, &t.pool);
    no.await.unwrap();
    let page = maker.ok(&at).await;
    let news = page.find("clerk may no longer see rows");
    let old = page.find("clerk may now see rows");
    assert!(news.unwrap() < old.unwrap(), "{page}");
    assert!(
        news.unwrap() < page.find("Renamed the table").unwrap(),
        "{page}"
    );
}

/// A formula is typed: looked at first, told where it is wrong, and saved as
/// a column, a rule, or an index over some rows.
async fn a_formula_is_typed<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let t = tenant(tt).await;
    let (maker, _) = person(tt, &t.pool, "maker", &ALL).await;
    let orders = "label=Orders&c0_name=Code&c0_kind=text&c0_size=20&c1_name=Price&c1_kind=number\
                  &c2_name=Amount&c2_kind=number";
    let at = make(&maker, orders).await;
    for line in ["code=a&price=5&amount=3", "code=b&price=-2&amount="] {
        maker.post("/ud_orders", line).await.saved();
    }
    // What nobody else may learn: a column no page tells of.
    let old = t.tables.get("ud_orders").await.unwrap();
    let old = old.table_spec().unwrap();
    let pin = DynColumn::new(DynIdent::column("pin").unwrap(), DynType::I64);
    let mut new = old.clone();
    new.columns.push(pin.nullable().secret());
    t.tables.apply(&old, &new, DataLoss::Refuse).await.unwrap();

    let form = maker.ok(&format!("{at}/new-formula")).await;
    for said in ["<code>price</code>", "<code>round(", "Look at the result"] {
        assert!(form.contains(said), "{said}: {form}");
    }
    assert!(!form.contains("pin</code>"), "{form}");

    let column = "name=Total&act=look&formula=";
    let look = change(&maker, &at, "new-formula", &format!("{column}price*amount")).await;
    assert_eq!(look.status, 200, "{}", look.body);
    assert!(look.body.contains("<strong>15</strong>"), "{}", look.body);
    assert!(column_of(&t, "ud_orders", "total").await.is_none());
    // The mark stands under the wrong word.
    for (formula, word, why) in [
        ("price*amont", "amont", "There is no column `amont`"),
        ("price*pin", "pin", "There is no column `pin`"),
        ("price%2Bcode", "code", ""),
        ("price*id", "id", "the key"),
        ("price*", "…", ""),
    ] {
        let body = format!("{column}{formula}").replace("act=look", "act=save");
        let bad = change(&maker, &at, "new-formula", &body).await;
        assert_eq!(bad.status, 422, "{formula}: {}", bad.body);
        let mark = format!("<mark>{word}</mark>");
        assert!(bad.body.contains(&mark), "{formula}: {}", bad.body);
        assert!(bad.body.contains(why), "{formula}: {}", bad.body);
    }
    let save = |formula: &str| format!("name=Total&act=save&formula={formula}");
    change(&maker, &at, "new-formula", &save("price*amount"))
        .await
        .saved();
    assert!(maker.ok("/ud_orders").await.contains("15"));
    let page = maker.ok(&format!("{at}/column/total")).await;
    assert!(page.contains("price * amount"), "{page}");
    change(&maker, &at, "column/total", &save("price*amount*2"))
        .await
        .saved();
    assert!(maker.ok("/ud_orders").await.contains("30"));

    // A rule: the row that breaks it is shown before, and refuses it.
    let rule = "name=Not+free&formula=price+%3E+0+or+amount+%3E+0";
    let look = change(&maker, &at, "new-rule", &format!("{rule}&act=look")).await;
    assert_eq!(look.status, 200, "{}", look.body);
    assert!(look.body.contains("Fits the rule"), "{}", look.body);
    let late = "name=Dear&formula=price+%3E+0&act=";
    let look = change(&maker, &at, "new-rule", &format!("{late}look")).await;
    assert!(look.body.contains("<strong>no</strong>"), "{}", look.body);
    let refused = change(&maker, &at, "new-rule", &format!("{late}save")).await;
    assert_eq!(refused.status, 422, "{}", refused.body);
    let both = format!("{rule}&a_column=price&a_op=gt&a_value=0");
    let both = change(&maker, &at, "new-rule", &both).await;
    assert_eq!(both.status, 422, "{}", both.body);
    let no = "name=Not+free&act=save&formula=price+%3E+-3";
    change(&maker, &at, "new-rule", no).await.saved();
    let broken = maker.post("/ud_orders", "code=c&price=-9&amount=1").await;
    assert!(broken.body.contains("Not free"), "{}", broken.body);

    // An index over some rows, where the database has one.
    let form = maker.ok(&format!("{at}/new-index")).await;
    let some = t.pool.dialect().kind() != DialectKind::Mysql;
    assert_eq!(form.contains(r#"name="formula""#), some, "{form}");
    if some {
        let index = "column=code&unique=on&act=save&formula=price+%3E+0";
        change(&maker, &at, "new-index", index).await.saved();
        maker
            .post("/ud_orders", "code=b&price=-1&amount=")
            .await
            .saved();
        let twice = maker.post("/ud_orders", "code=a&price=1&amount=1").await;
        assert_ne!(twice.status, 303, "{}", twice.body);
    }
}

/// The file has the rows the list shows, and nothing a spreadsheet would run.
async fn rows_are_exported<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let t = tenant(tt).await;
    let (maker, _) = person(tt, &t.pool, "maker", &ALL).await;
    let cities = "label=Cities&c0_name=Name&c0_kind=text&c0_size=40&c1_name=People&c1_kind=number";
    make(&maker, cities).await;
    let old = t.tables.get("ud_cities").await.unwrap();
    let old = old.table_spec().unwrap();
    let mut new = old.clone();
    let pin = DynColumn::new(DynIdent::column("pin").unwrap(), DynType::I64);
    new.columns.push(pin.nullable().secret());
    t.tables.apply(&old, &new, DataLoss::Refuse).await.unwrap();
    for line in [
        "name=Rome&people=3",
        "name=%3D1%2B1&people=-4",
        "name=Romsey&people=",
    ] {
        maker.post("/ud_cities", line).await.saved();
    }
    let list = maker.ok("/ud_cities?q=Rom").await;
    let link = "/ud_cities/__data/export?q=Rom";
    assert!(list.contains(link), "{list}");
    let form = maker.ok(link).await;
    assert!(form.contains("<strong>2</strong>"), "{form}");
    assert!(form.contains(r#"name="q" value="Rom""#), "{form}");

    let file = "/ud_cities/__data/export.csv";
    let all = maker.ok(file).await;
    assert_eq!(
        all.lines().collect::<Vec<_>>(),
        ["id,name,people", "1,Rome,3", "2,'=1+1,-4", "3,Romsey,"]
    );
    let some = maker.ok(&format!("{file}?q=Rom&_split=semicolon")).await;
    assert_eq!(
        some.lines().collect::<Vec<_>>(),
        ["id;name;people", "1;Rome;3", "3;Romsey;"]
    );
    let raw = maker.ok(&format!("{file}?_raw=1")).await;
    assert!(raw.contains("2,=1+1,-4"), "{raw}");

    // `dyn_table.view` is no right to the rows.
    let (other, _) = person(tt, &t.pool, "other", &ALL).await;
    for page in [link, file] {
        assert_eq!(other.get(page).await.status, 404, "{page}");
    }
    let (reader, _) = person(
        tt,
        &t.pool,
        "reader",
        &["auth.access_admin", "ud_cities.view"],
    )
    .await;
    assert_eq!(reader.ok(file).await, all);
    // More rows than one read takes.
    let model = fixture::live(&t.pool, "ud_cities").await;
    let rows: Vec<_> = (0..2100)
        .map(|n| json!({ "name": format!("c{n}"), "people": n }))
        .map(|r| r.as_object().unwrap().clone())
        .collect();
    model.insert_many(&rows, &t.pool).await.unwrap();
    let long = reader.ok(file).await;
    assert_eq!(long.lines().count(), 2104);
    assert_eq!(long.matches("id,name").count(), 1);
}

rustango::two_tenants_test! {
    scenarios: [
        rows_are_exported,
        a_formula_is_typed,
        roles_are_chosen_for_a_table,
        rights_are_saved_all_or_none,
        a_long_list_says_it_is_cut,
        columns_are_added_changed_and_dropped,
        a_choice_may_hold_a_comma,
        a_change_ends_with_its_audit_entry,
        a_table_is_renamed_and_dropped,
        an_unfinished_change_is_finished_or_taken_back,
        a_losing_change_is_not_finished_by_anyone,
        a_reader_of_a_table_sees_no_roles,
        a_drift_of_a_secret_column_has_no_name,
        indexes_rules_and_links_are_made,
        a_secret_column_is_on_no_page,
        a_new_table_may_have_an_old_name_and_its_parts,
        a_broken_rule_is_named,
        a_form_asks_the_validators,
        the_history_tells_who_may_see_a_table,
    ],
}
