//! The shipped system files from today's models (checked by an
//! every-feature build; `RUSTANGO_WRITE_SYSTEM=1` rewrites them).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};

use super::super::state::{Backend, Target};
use super::super::LoadError;

/// Framework table → its system app id. Frozen: deployed ledgers store
/// the id, so it must not follow the model's module path.
pub(super) const APP_IDS: &[(&str, &str)] = &[
    ("rustango_admin_role_permissions", "rustango_admin_staff"),
    ("rustango_admin_roles", "rustango_admin_staff"),
    ("rustango_admin_user_permissions", "rustango_admin_staff"),
    ("rustango_admin_user_roles", "rustango_admin_staff"),
    ("rustango_admin_users", "rustango_admin_user"),
    ("rustango_agent_grants", "rustango_tenancy_agents"),
    (
        "rustango_agent_skill_permissions",
        "rustango_tenancy_agents",
    ),
    ("rustango_agent_skill_resources", "rustango_tenancy_agents"),
    ("rustango_agent_skill_tools", "rustango_tenancy_agents"),
    ("rustango_agent_skills", "rustango_tenancy_agents"),
    ("rustango_agents", "rustango_tenancy_agents"),
    ("rustango_api_keys", "rustango_tenancy_auth_backends"),
    ("rustango_audit_log", "rustango_audit"),
    ("rustango_content_types", "rustango_contenttypes"),
    ("rustango_db_servers", "rustango_tenancy_db_server_registry"),
    ("rustango_media", "rustango_media"),
    ("rustango_media_collections", "rustango_media_collection"),
    ("rustango_media_tag_links", "rustango_media_tag"),
    ("rustango_media_tags", "rustango_media_tag"),
    ("rustango_operators", "rustango_tenancy_auth_registry"),
    ("rustango_org_hosts", "rustango_tenancy_org_host_registry"),
    ("rustango_orgs", "rustango_tenancy_org_registry"),
    ("rustango_permissions", "rustango_tenancy_permissions"),
    (
        "rustango_provisioning_events",
        "rustango_tenancy_provision_store_registry",
    ),
    (
        "rustango_provisioning_runs",
        "rustango_tenancy_provision_store_registry",
    ),
    ("rustango_role_permissions", "rustango_tenancy_permissions"),
    ("rustango_roles", "rustango_tenancy_permissions"),
    (
        "rustango_shared_sso_providers",
        "rustango_tenancy_sso_registry",
    ),
    ("rustango_sso_invites", "rustango_sso_policy_models"),
    ("rustango_sso_landing_rules", "rustango_sso_policy_models"),
    ("rustango_sso_links", "rustango_sso_link"),
    // Apart from the columns: the table needs `tenancy`, the columns do not.
    (
        "rustango_sso_pending_signups",
        "rustango_tenancy_sso_pending_signups",
    ),
    ("rustango_sso_providers", "rustango_sso_provider"),
    (
        "rustango_sso_shared_overrides",
        "rustango_sso_policy_models",
    ),
    ("rustango_sso_tenant_policy", "rustango_sso_policy_models"),
    (
        "rustango_tenant_databases",
        "rustango_tenancy_db_server_registry",
    ),
    (
        "rustango_tenant_siblings",
        "rustango_tenancy_siblings_registry",
    ),
    ("rustango_used_jti", "rustango_tenancy_used_jti_registry"),
    ("rustango_user_permissions", "rustango_tenancy_permissions"),
    ("rustango_user_roles", "rustango_tenancy_permissions"),
    ("rustango_user_totp", "rustango_tenancy_user_totp"),
    ("rustango_users", "rustango_tenancy_auth"),
];

/// The system app id of framework `table`.
pub(super) fn app_id(table: &str) -> Option<&'static str> {
    APP_IDS.iter().find(|(t, _)| *t == table).map(|(_, a)| *a)
}

/// Columns shipped in an app of their own: `(table, column, app)`. Once
/// feature-gated, or added after the table's app shipped its `0001`; the
/// apps stay, as deployed ledgers hold their ids.
const GATED_COLUMNS: &[(&str, &str, &str)] = &[
    ("rustango_admin_users", "email", "rustango_admin_sso"),
    ("rustango_admin_users", "joined_at", "rustango_admin_joined"),
    (
        "rustango_orgs",
        "login_generation",
        "rustango_tenancy_org_login_generation",
    ),
    ("rustango_roles", "managed", "rustango_tenancy_role_managed"),
    (
        "rustango_shared_sso_providers",
        "pages",
        "rustango_tenancy_sso_registry_pages",
    ),
    (
        "rustango_shared_sso_providers",
        "central_callback",
        "rustango_tenancy_sso_registry_central",
    ),
    (
        "rustango_shared_sso_providers",
        "signup_approval",
        "rustango_tenancy_sso_signup_approval_registry",
    ),
    (
        "rustango_sso_providers",
        "pages",
        "rustango_sso_provider_pages",
    ),
    (
        "rustango_sso_providers",
        "signup_approval",
        "rustango_sso_signup_approval",
    ),
    (
        "rustango_sso_shared_overrides",
        "pages",
        "rustango_sso_policy_pages",
    ),
    (
        "rustango_sso_shared_overrides",
        "signup_approval",
        "rustango_sso_signup_approval",
    ),
    (
        "rustango_tenant_databases",
        "made_by_app",
        "rustango_tenancy_tenant_database_app",
    ),
    ("rustango_users", "email", "rustango_sso"),
    ("rustango_users", "joined_at", "rustango_auth_joined"),
];

/// Indexes the framework made outside its models before they were declared
/// (design item 24): `(index, app)`. Each ships as an `adopt_column` of its
/// first column, so it is verified if present and created if not.
const SIDE_INDEXES: &[(&str, &str)] = &[(
    "rustango_content_types_natural_key",
    "rustango_contenttypes_natural_key",
)];

/// Rows an app seeds after its tables: `(app, ops)`. Idempotent, so a
/// re-run or a hand-made row inserts nothing twice.
const SEEDS: &[(&str, fn() -> Vec<Value>)] = &[("rustango_admin_staff", staff_role_seed)];

/// The managed `staff` role, holding `auth.access_admin` only: one
/// statement per op, as a driver runs one at a time.
fn staff_role_seed() -> Vec<Value> {
    let role = crate::admin::staff::STAFF_ROLE;
    let codename = crate::admin::access::ACCESS_ADMIN_CODENAME;
    let roles = "{{t:rustango_admin_roles}}";
    let perms = "{{t:rustango_admin_role_permissions}}";
    // Per backend: MySQL's default collation would match `Staff` too.
    let per_backend = |sql: &dyn Fn(&dyn crate::sql::Dialect) -> String| {
        json!({
            "postgres": sql(super::super::render::dialect(Backend::Postgres)),
            "mysql": sql(super::super::render::dialect(Backend::Mysql)),
            "sqlite": sql(super::super::render::dialect(Backend::Sqlite)),
        })
    };
    // Any spelling blocks the insert: MySQL's unique key folds case.
    let role_up = json!({"any": format!(
        "INSERT INTO {roles} ({{{{c:name}}}}, {{{{c:description}}}}, {{{{c:managed}}}}) \
         SELECT '{role}', 'May enter the admin. Other roles say what they see.', TRUE \
         WHERE NOT EXISTS (SELECT 1 FROM {roles} WHERE {{{{c:name}}}} = '{role}')"
    )});
    // Only the managed role, named exactly: a hand-made `Staff` gets no access.
    let perm_up = per_backend(&|d| {
        let named = d.exact_text_eq("r.{{c:name}}", &format!("'{role}'"));
        format!(
            "INSERT INTO {perms} ({{{{c:role_id}}}}, {{{{c:codename}}}}) \
             SELECT r.{{{{c:rustango_admin_roles.id}}}}, '{codename}' FROM {roles} r \
             WHERE {named} AND r.{{{{c:managed}}}} = TRUE \
             AND NOT EXISTS (SELECT 1 FROM {perms} x WHERE x.{{{{c:role_id}}}} = r.{{{{c:rustango_admin_roles.id}}}} \
             AND x.{{{{c:codename}}}} = '{codename}')"
        )
    });
    let op = |id: &str, read: Vec<&str>, write: &str, up: Value| {
        json!({"op": "data_sql", "id": id,
            "tables": {"read": read, "write": [write]},
            "up": up,
            "down": {"noop": "the seed inserts only what is missing, so a re-run is safe"},
            "allow": [{"code": super::super::Code::Noop.as_str(),
                "reason": "the seeded role stays on rollback; a superuser may delete it"}]})
    };
    vec![
        op("staff_role_v1", vec![], "rustango_admin_roles", role_up),
        op(
            "staff_role_access_v1",
            vec!["rustango_admin_roles"],
            "rustango_admin_role_permissions",
            perm_up,
        ),
    ]
}

/// Whether the compiled models hold `table` (and `column` of it).
/// The system files today's models give: `(app, stem, text)`. Each app's
/// `0001_initial` adopts its tables; FKs into another app depend on it.
///
/// # Errors
/// A framework model engine v2 cannot hold.
pub(crate) fn generate() -> Result<Vec<(String, String, String)>, LoadError> {
    let snap = crate::migrate::snapshot::SchemaSnapshot::from_registry();
    let backends = [Backend::Postgres, Backend::Mysql, Backend::Sqlite];
    // Table → (app, target), from `APP_IDS` and the model's scope.
    let mut owner: BTreeMap<String, (String, Target)> = BTreeMap::new();
    for e in inventory::iter::<crate::core::ModelEntry> {
        let t = e.schema.table;
        if !crate::migrate::library::TableOwner::is_framework(t)
            || !e.schema.managed
            || e.schema.is_view
        {
            continue;
        }
        let target = Target::from(e.schema.scope);
        let app =
            app_id(t).unwrap_or_else(|| panic!("framework table `{t}` has no entry in APP_IDS"));
        owner.insert(t.to_owned(), (app.to_owned(), target));
    }
    let mut ops: BTreeMap<String, (Target, Vec<Value>, BTreeSet<String>)> = BTreeMap::new();
    for t in snap.tables.iter().filter(|t| owner.contains_key(&t.name)) {
        let (app, target) = owner[&t.name].clone();
        let mut state = super::super::make::table_of(t, &snap, &backends, "system")?;
        state.scope = target;
        let gated: Vec<&(&str, &str, &str)> =
            GATED_COLUMNS.iter().filter(|g| g.0 == t.name).collect();
        let mut fields = Vec::new();
        let mut deps: BTreeSet<String> = BTreeSet::new();
        for c in &state.columns {
            if let Some(g) = gated.iter().find(|g| g.1 == c.column) {
                let col = ops
                    .entry(g.2.to_owned())
                    .or_insert_with(|| (target, Vec::new(), BTreeSet::new()));
                // The column's own indexes go with it.
                let own: Vec<&super::super::state::IndexDef> = state
                    .indexes
                    .iter()
                    .filter(|i| i.columns == [c.column.clone()])
                    .collect();
                col.2.insert(format!("{app}:0001_initial"));
                if let Some((.., from)) = super::BACKFILLED
                    .iter()
                    .find(|b| b.0 == t.name && b.1 == c.column)
                {
                    assert!(own.is_empty(), "a backfilled column has no index");
                    col.1.extend(backfill_ops(&t.name, c, from));
                    continue;
                }
                let mut op = json!({"op": "adopt_column", "table": t.name,
                    "column": super::super::make::field_json(c, None)});
                if !own.is_empty() {
                    op["indexes"] = serde_json::to_value(&own).expect("indexes");
                }
                col.1.push(op);
                continue;
            }
            let fk = state
                .fks
                .iter()
                .find(|f| f.columns.first() == Some(&c.column));
            fields.push(super::super::make::field_json(c, fk));
            if let Some(f) = fk {
                if let Some((other, _)) = owner.get(&f.to).filter(|(o, _)| *o != app) {
                    deps.insert(format!("{other}:0001_initial"));
                }
            }
        }
        let mut table = json!({"name": t.name, "scope": target.as_str(), "fields": fields});
        if let Some(c) = &state.comment {
            table["comment"] = json!(c);
        }
        let mut op = json!({"op": "adopt_table", "table": table});
        let gated_cols: Vec<&str> = gated.iter().map(|g| g.1).collect();
        let mut indexes: Vec<&super::super::state::IndexDef> = Vec::new();
        for i in &state.indexes {
            if i.columns.len() == 1 && gated_cols.contains(&i.columns[0].as_str()) {
                continue;
            }
            let Some((_, side)) = SIDE_INDEXES.iter().find(|s| s.0 == i.name) else {
                indexes.push(i);
                continue;
            };
            let first = &i.columns[0];
            let c = state
                .columns
                .iter()
                .find(|c| c.column == *first)
                .expect("an index column is in its table");
            let entry = ops
                .entry((*side).to_owned())
                .or_insert_with(|| (target, Vec::new(), BTreeSet::new()));
            entry.1.push(json!({"op": "adopt_column", "table": t.name,
                "column": super::super::make::field_json(c, None), "indexes": [i]}));
            entry.2.insert(format!("{app}:0001_initial"));
        }
        if !indexes.is_empty() {
            op["indexes"] = serde_json::to_value(&indexes).expect("indexes");
        }
        if !state.checks.is_empty() {
            op["checks"] = serde_json::to_value(&state.checks).expect("checks");
        }
        let entry = ops
            .entry(app.clone())
            .or_insert_with(|| (target, Vec::new(), BTreeSet::new()));
        entry.1.push(op);
        entry.2.extend(deps);
    }
    ops.into_iter()
        .map(|(app, (target, mut list, deps))| {
            list = fk_order(list);
            if let Some((_, seed)) = SEEDS.iter().find(|(a, _)| *a == app) {
                list.extend(seed());
            }
            let mut body = json!({"engine": 2, "id": "0001_initial", "app": app,
                "target": target.as_str(), "operations": list});
            if !deps.is_empty() {
                body["depends_on"] = json!(deps);
            }
            let text = super::super::format::text(&mut body, &format!("system/{app}"))?;
            Ok((app, "0001_initial".to_owned(), text))
        })
        .collect()
}

/// A [`super::BACKFILLED`] column's ops. Adopted (added if missing) with no
/// default: SQLite refuses `now`, PG/MySQL would stamp every old row. Given
/// its default before the copy, so rows old writers insert meanwhile get it,
/// then NOT NULL. A column engine v1 made already is adopted as it ends.
fn backfill_ops(table: &str, c: &super::super::state::ColumnDef, from: &str) -> Vec<Value> {
    let col = &c.column;
    let mut bare = c.clone();
    bare.nullable = true;
    bare.default = None;
    bare.portable_default = None;
    let mut defaulted = c.clone();
    defaulted.nullable = true;
    let alter = |a, b| {
        json!({"op": "alter_column", "table": table, "column": col,
            "changes": super::super::make::changes(a, b)})
    };
    vec![
        json!({"op": "adopt_column", "table": table,
            "column": super::super::make::field_json(&bare, None)}),
        alter(&bare, &defaulted),
        json!({"op": "data_sql", "id": format!("{col}_v1"),
            "tables": {"read": [table], "write": [format!("{table}.{col}")]},
            "up": {"any": format!(
                "UPDATE {{{{t:{table}}}}} SET {{{{c:{col}}}}} = {{{{c:{from}}}}} \
                 WHERE {{{{c:{col}}}}} IS NULL")},
            "down": {"noop": "the copy fills only NULLs, so a re-run is safe"},
            "allow": [{"code": super::super::Code::Noop.as_str(),
                "reason": "adopt_column keeps the column on rollback"}]}),
        alter(&defaulted, c),
    ]
}

/// The ops by name, each after the tables its FKs point at in this app.
fn fk_order(mut list: Vec<Value>) -> Vec<Value> {
    let name = |o: &Value| o["table"]["name"].as_str().unwrap_or_default().to_owned();
    list.sort_by_key(name);
    let mine: BTreeSet<String> = list.iter().map(name).collect();
    let targets = |o: &Value| -> BTreeSet<String> {
        o["table"]["fields"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| f["fk"]["to"].as_str().map(str::to_owned))
            .filter(|t| mine.contains(t) && *t != name(o))
            .collect()
    };
    let mut placed: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::with_capacity(list.len());
    while !list.is_empty() {
        let at = list
            .iter()
            .position(|o| targets(o).is_subset(&placed))
            .unwrap_or(0);
        let o = list.remove(at);
        placed.insert(name(&o));
        out.push(o);
    }
    out
}
