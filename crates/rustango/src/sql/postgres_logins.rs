//! Postgres logins: roles, `GRANT`s on databases and schemas, and the
//! catalog reads (`pg_*` ACLs, `pg_shdepend`) behind `check` and `drop`.

// Half of these wait for the login admin; tests call them all now.
#![cfg_attr(not(test), allow(dead_code))]

use super::logins::{
    placeholders, privilege_words, ActFor, AdminQuery, AdminStmt, Allowed, At, Defined, Grant,
    GrantTarget, Grantee, Held, LoginEmitter, NoSchemaScope, Object, Planned, Privileges, Rebuild,
    ServerCaps,
};
use super::postgres::escape_string_literal;
use super::server::{DatabaseName, DbIdent, Login, LoginPassword, Rights, ServerAccount};
use super::{CompiledStatement, Dialect as _, Postgres};

const TABLE_RIGHTS: &str = "SELECT, INSERT, UPDATE, DELETE";
const SEQUENCE_RIGHTS: &str = "USAGE, SELECT, UPDATE";

/// What [`TABLE_RIGHTS`] and [`SEQUENCE_RIGHTS`] show as in the catalogs.
const ROW_PRIVILEGES: &[&str] = &["SELECT", "INSERT", "UPDATE", "DELETE"];
const SEQUENCE_PRIVILEGES: &[&str] = &["USAGE", "SELECT", "UPDATE"];
/// Default privileges: rows and sequences, and in the own schema routines and types.
const SIBLING_DEFAULTS: &[&str] = &["SELECT", "INSERT", "UPDATE", "DELETE", "USAGE"];
const OWN_DEFAULTS: &[&str] = &["SELECT", "INSERT", "UPDATE", "DELETE", "USAGE", "EXECUTE"];

/// User schemas: not the catalogs, `pg_toast` or temp schemas.
const USER_SCHEMA: &str =
    "n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg\\_%'";

fn q(name: &str) -> String {
    Postgres.quote_ident(name)
}

/// `16` of `16.4 (Debian …)`; 0 when unreadable.
fn pg_major(version: &str) -> u32 {
    version
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .and_then(|m| m.parse().ok())
        .unwrap_or(0)
}

/// What `rights` give on what the running login makes later in schema `s`
/// (quoted). `own`: the tenant's own schema, which also holds its routines
/// and types. Read-only gets nothing later.
fn schema_defaults(s: &str, to: &str, rights: Rights, own: bool) -> Vec<String> {
    if rights == Rights::Read {
        return Vec::new();
    }
    let later = |what: &str| format!("ALTER DEFAULT PRIVILEGES IN SCHEMA {s} GRANT {what} TO {to}");
    let mut out = vec![
        later(&format!("{TABLE_RIGHTS} ON TABLES")),
        later(&format!("{SEQUENCE_RIGHTS} ON SEQUENCES")),
    ];
    if own {
        out.push(later("EXECUTE ON FUNCTIONS"));
        out.push(later("USAGE ON TYPES"));
    }
    out
}

/// [`schema_defaults`], then `USAGE` on the schema last: until it lands
/// the rest is out of reach, so a run stopped half way leaves nothing usable.
/// Existing objects come from [`LoginEmitter::object_grants_sql`].
fn schema_grants(s: &str, to: &str, rights: Rights, own: bool) -> Vec<String> {
    let usage = if rights == Rights::Migrate {
        "USAGE, CREATE"
    } else {
        "USAGE"
    };
    let mut out = schema_defaults(s, to, rights, own);
    out.push(format!("GRANT {usage} ON SCHEMA {s} TO {to}"));
    out
}

/// The schema a grant's objects live in, where, and whether it is the
/// tenant's own; `None` where no object grant applies.
fn object_home(grant: &Grant) -> Option<(String, At, bool)> {
    match &grant.on {
        GrantTarget::Own(scope) => match (scope.schema_parts(), scope.db()) {
            (Some((_, schema)), _) => Some((schema.to_owned(), At::Server, true)),
            // The login owns what it migrates: nothing to grant.
            (None, Some(_)) if grant.rights == Rights::Migrate => None,
            (None, Some(db)) => Some(("public".to_owned(), At::Database(db.clone()), true)),
            (None, None) => None,
        },
        GrantTarget::Sibling { name, home } => {
            Some((name.as_str().to_owned(), home.clone(), false))
        }
        GrantTarget::ExtensionSchema(_) => None,
    }
}

/// Everything [`schema_grants`] may have given, taken back.
fn schema_revokes(s: &str, from: &str) -> Vec<String> {
    let mut out = vec![
        format!("REVOKE ALL ON ALL TABLES IN SCHEMA {s} FROM {from}"),
        format!("REVOKE ALL ON ALL SEQUENCES IN SCHEMA {s} FROM {from}"),
        format!("REVOKE ALL ON ALL FUNCTIONS IN SCHEMA {s} FROM {from}"),
    ];
    for kind in ["TABLES", "SEQUENCES", "FUNCTIONS", "TYPES"] {
        out.push(format!(
            "ALTER DEFAULT PRIVILEGES IN SCHEMA {s} REVOKE ALL ON {kind} FROM {from}"
        ));
    }
    out.push(format!("REVOKE ALL ON SCHEMA {s} FROM {from}"));
    out
}

/// The revoke of a `default` row, `schema:objtype:owner` (`*` for no schema).
fn default_revoke(object: &str, privilege: &str, from: &str) -> Option<String> {
    let mut parts = object.splitn(3, ':');
    let (schema, objtype, owner) = (parts.next()?, parts.next()?, parts.next()?);
    let on = match objtype {
        "r" => "TABLES",
        "S" => "SEQUENCES",
        "f" => "FUNCTIONS",
        "T" => "TYPES",
        "n" => "SCHEMAS",
        _ => return None,
    };
    let schema = if schema == "*" {
        String::new()
    } else {
        format!(" IN SCHEMA {}", q(schema))
    };
    Some(format!(
        "ALTER DEFAULT PRIVILEGES FOR ROLE {}{schema} REVOKE {privilege} ON {on} FROM {from}",
        q(owner)
    ))
}

/// A `pg_class` row's kind: sequences revoke `ON SEQUENCE`.
const RELATION_KIND: &str = "CASE WHEN c.relkind = 'S' THEN 'sequence' ELSE 'table' END";
/// `schema.name(args)`, as `ON ROUTINE` reads it back.
const ROUTINE_NAME: &str = "n.nspname || '.' || p.proname || '(' \
    || pg_catalog.pg_get_function_identity_arguments(p.oid) || ')'";
/// `schema:objtype:owner`: default privileges belong to the login that creates.
const DEFAULT_NAME: &str = "COALESCE(n.nspname::text, '*') || ':' || d.defaclobjtype::text \
    || ':' || pg_catalog.pg_get_userbyid(d.defaclrole)::text";

/// The grantee of an ACL entry, `PUBLIC` for oid 0.
const GRANTEE: &str = "CASE WHEN a.grantee = 0 THEN 'PUBLIC' \
                       ELSE pg_catalog.pg_get_userbyid(a.grantee)::text END";

fn names(logins: &[Login]) -> Vec<String> {
    logins
        .iter()
        .map(|l| l.name().as_str().to_owned())
        .collect()
}

/// `AND <expr> NOT IN ($from, …)`, or nothing for no logins.
fn not_in(expr: &str, n: usize, from: usize) -> String {
    if n == 0 {
        String::new()
    } else {
        format!(" AND {expr} NOT IN ({})", placeholders(n, Some(from)))
    }
}

impl LoginEmitter for Postgres {
    fn caps_sql(&self) -> &'static str {
        "SELECT 'version', current_setting('server_version')"
    }

    /// Postgres has none of MySQL's switches.
    fn caps(&self, settings: &[(String, String)]) -> ServerCaps {
        ServerCaps {
            version: settings
                .iter()
                .find(|(n, _)| n == "version")
                .map(|(_, v)| v.clone())
                .unwrap_or_default(),
            is_mariadb: false,
            dual_passwords: false,
            partial_revokes: false,
            system_user: false,
            log_bin: false,
            log_bin_trust_function_creators: false,
        }
    }

    fn login_exists_sql(&self, login: &Login) -> CompiledStatement {
        CompiledStatement::with_text(
            "SELECT count(*) FROM pg_catalog.pg_roles WHERE rolname = $1",
            [login.name().as_str().to_owned()],
        )
    }

    /// A SCRAM verifier where it can be built, so the server log never
    /// holds the password; else the text in a mode-proof literal.
    fn create_login_sql(&self, login: &Login, password: &LoginPassword) -> String {
        format!(
            "CREATE ROLE {} LOGIN PASSWORD {}",
            q(login.name().as_str()),
            escape_string_literal(&password.pg_secret())
        )
    }

    /// NOINHERIT: a membership granted later never adds rights unasked.
    fn ensure_login_sql(&self, login: &Login, password: &LoginPassword) -> String {
        format!(
            "CREATE ROLE {} LOGIN NOINHERIT PASSWORD {}",
            q(login.name().as_str()),
            escape_string_literal(&password.pg_secret())
        )
    }

    /// No dual passwords: the old one stops working at once.
    fn alter_login_password_sql(
        &self,
        _caps: &ServerCaps,
        login: &Login,
        password: &LoginPassword,
        _retain: bool,
    ) -> String {
        format!(
            "ALTER ROLE {} PASSWORD {}",
            q(login.name().as_str()),
            escape_string_literal(&password.pg_secret())
        )
    }

    fn discard_old_password_sql(&self, _caps: &ServerCaps, _login: &Login) -> Option<String> {
        None
    }

    fn drop_login_sql(&self, login: &Login) -> String {
        format!("DROP ROLE IF EXISTS {}", q(login.name().as_str()))
    }

    fn disable_login_sql(&self, login: &Login) -> String {
        format!("ALTER ROLE {} NOLOGIN", q(login.name().as_str()))
    }

    /// SUPERUSER, REPLICATION, BYPASSRLS and (PG 16+) CREATEDB only a
    /// holder may name, even to unset; `check` reads them instead.
    fn login_options_sql(&self, _caps: &ServerCaps, login: &Login) -> Vec<String> {
        vec![format!(
            "ALTER ROLE {} LOGIN NOINHERIT NOCREATEROLE",
            q(login.name().as_str())
        )]
    }

    /// PG 16+ lets a CREATEROLE login alter or drop only roles it holds
    /// ADMIN OPTION on, so a replaced admin may not touch older logins.
    /// Ending sessions needs membership or `pg_signal_backend`.
    fn tenant_rights_sql(&self, db: &DatabaseName, login: &Login) -> Option<CompiledStatement> {
        Some(CompiledStatement::with_text(
            "SELECT \
                  (SELECT me.rolsuper OR pg_has_role(current_user, d.datdba, 'USAGE') \
                     FROM pg_database d WHERE d.datname = $1), \
                  (SELECT CASE WHEN current_setting('server_version_num')::int >= 160000 \
                     THEN pg_has_role(current_user, t.oid, 'MEMBER WITH ADMIN OPTION') \
                     ELSE me.rolsuper OR me.rolcreaterole END \
                     FROM pg_roles t WHERE t.rolname = $2), \
                  me.rolsuper OR pg_has_role(current_user, 'pg_signal_backend', 'USAGE') \
                     OR COALESCE((SELECT pg_has_role(current_user, t.oid, 'USAGE') \
                     FROM pg_roles t WHERE t.rolname = $2), false) \
                  FROM pg_roles me WHERE me.rolname = current_user",
            [db.as_str().to_owned(), login.name().as_str().to_owned()],
        ))
    }

    /// Never waits; the key is the schema-mode role lock's.
    fn login_lock_sql(&self, login: &Login) -> CompiledStatement {
        CompiledStatement::with_text(
            "SELECT pg_try_advisory_lock(hashtext($1))::text",
            [format!("rustango.tenant-role:{}", login.name())],
        )
    }

    fn login_unlock_sql(&self, login: &Login) -> CompiledStatement {
        CompiledStatement::with_text(
            "SELECT pg_advisory_unlock(hashtext($1))::text",
            [format!("rustango.tenant-role:{}", login.name())],
        )
    }

    /// Database mode: the database by name, the `public` schema inside it.
    fn planned(&self, _caps: &ServerCaps, grant: &Grant) -> Planned {
        let rights = grant.rights;
        let migrate = rights == Rights::Migrate;
        let only = |p: &[&'static str]| Privileges::Only(p.to_vec());
        let or_any = |p: &[&'static str]| if migrate { Privileges::Any } else { only(p) };
        let in_schema = |s: &str, own: bool| {
            let named = Object::Named(s.to_owned());
            let inside = || Object::Inside(s.to_owned());
            let usage: &[&'static str] = if migrate {
                &["USAGE", "CREATE"]
            } else {
                &["USAGE"]
            };
            let mut out = vec![Allowed::new(&["schema"], named, only(usage)).required()];
            if rights == Rights::Read {
                out.push(Allowed::new(&["table"], inside(), only(&["SELECT"])));
                return out;
            }
            out.push(Allowed::new(&["table"], inside(), or_any(ROW_PRIVILEGES)));
            out.push(Allowed::new(
                &["sequence"],
                inside(),
                or_any(SEQUENCE_PRIVILEGES),
            ));
            let later: &[&'static str] = if own { OWN_DEFAULTS } else { SIBLING_DEFAULTS };
            out.push(Allowed::new(&["default"], inside(), or_any(later)));
            if own {
                out.push(Allowed::new(&["routine"], inside(), or_any(&["EXECUTE"])));
                out.push(Allowed::new(&["type"], inside(), or_any(&["USAGE"])));
            }
            out
        };
        match &grant.on {
            GrantTarget::Own(scope) => match (scope.schema_parts(), scope.db()) {
                (Some((database, schema)), _) => Planned {
                    allowed: in_schema(schema, true),
                    reach: vec![database.to_owned()],
                    tables_in: Some(schema.to_owned()),
                    home: At::Server,
                },
                (None, Some(db)) => {
                    let on_db: &[&'static str] = if migrate {
                        &["CONNECT", "CREATE", "TEMPORARY", "TEMP"]
                    } else {
                        &["CONNECT"]
                    };
                    let mut allowed = vec![Allowed::new(
                        &["database"],
                        Object::Named(db.as_str().to_owned()),
                        only(on_db),
                    )
                    .required()];
                    allowed.extend(in_schema("public", true));
                    Planned {
                        allowed,
                        reach: Vec::new(),
                        tables_in: Some("public".to_owned()),
                        home: At::Database(db.clone()),
                    }
                }
                (None, None) => Planned::default(),
            },
            GrantTarget::Sibling { name, home } => Planned {
                allowed: in_schema(name.as_str(), false),
                reach: Vec::new(),
                tables_in: Some(name.as_str().to_owned()),
                home: home.clone(),
            },
            // Not required: PUBLIC often holds it, and a grantor without
            // grant option there grants nothing.
            GrantTarget::ExtensionSchema(schema) => Planned {
                allowed: vec![Allowed::new(
                    &["schema"],
                    Object::Named(schema.clone()),
                    only(&["USAGE"]),
                )],
                reach: Vec::new(),
                tables_in: None,
                home: At::Server,
            },
        }
    }

    /// Objects are quoted from the row's parts; privileges are catalog words.
    fn revoke_held_sql(&self, _caps: &ServerCaps, held: &Held, from: Grantee<'_>) -> Vec<String> {
        let (g, account) = match from {
            Grantee::Public => ("PUBLIC".to_owned(), false),
            Grantee::Account(a) => (q(&a.user), true),
        };
        let o = held.object.as_str();
        let one = |sql: Option<String>| sql.into_iter().collect::<Vec<_>>();
        let in_schema = |o: &str| o.split_once('.').map(|(s, t)| format!("{}.{}", q(s), q(t)));
        match held.kind.as_str() {
            "attribute" if account => one([
                "superuser",
                "createrole",
                "createdb",
                "replication",
                "bypassrls",
            ]
            .contains(&o)
            .then(|| format!("ALTER ROLE {g} NO{}", o.to_uppercase()))),
            "member" if account => vec![format!("REVOKE {} FROM {g}", q(o))],
            kind => {
                let Some(p) = privilege_words(&held.privilege).map(|w| w.join(", ")) else {
                    return Vec::new();
                };
                one(match kind {
                    "database" => Some(format!("REVOKE {p} ON DATABASE {} FROM {g}", q(o))),
                    "schema" => Some(format!("REVOKE {p} ON SCHEMA {} FROM {g}", q(o))),
                    "type" => in_schema(o).map(|t| format!("REVOKE {p} ON TYPE {t} FROM {g}")),
                    "table" => in_schema(o).map(|t| format!("REVOKE {p} ON TABLE {t} FROM {g}")),
                    "sequence" => {
                        in_schema(o).map(|t| format!("REVOKE {p} ON SEQUENCE {t} FROM {g}"))
                    }
                    "routine" => o.split_once('(').and_then(|(name, args)| {
                        in_schema(name)
                            .map(|n| format!("REVOKE {p} ON ROUTINE {n}({args} FROM {g}"))
                    }),
                    "default" => default_revoke(o, &p, &g),
                    _ => None,
                })
            }
        }
    }

    fn account_of(&self, grantee: &str) -> Option<ServerAccount> {
        (grantee != "PUBLIC").then(|| ServerAccount {
            user: grantee.to_owned(),
            host: None,
        })
    }

    /// A new database grants PUBLIC CONNECT and TEMP: taken back, so other
    /// tenants' logins stay out. Schema grants run inside the database.
    fn grant_sql(
        &self,
        _caps: &ServerCaps,
        grant: &Grant,
        to: &ServerAccount,
    ) -> Result<Vec<AdminStmt>, NoSchemaScope> {
        let r = q(&to.user);
        let rights = grant.rights;
        Ok(match &grant.on {
            GrantTarget::Own(scope) => match (scope.schema_parts(), scope.db()) {
                (Some((_, schema)), _) => schema_grants(&q(schema), &r, rights, true)
                    .into_iter()
                    .map(AdminStmt::server_stmt)
                    .collect(),
                (None, Some(db)) => {
                    let d = q(db.as_str());
                    let on_db = if rights == Rights::Migrate {
                        "ALL PRIVILEGES"
                    } else {
                        "CONNECT"
                    };
                    let inside = At::Database(db.clone());
                    let mut out = vec![
                        AdminStmt::server_stmt(format!("REVOKE ALL ON DATABASE {d} FROM PUBLIC")),
                        AdminStmt::server_stmt(format!("GRANT {on_db} ON DATABASE {d} TO {r}")),
                    ];
                    // PG 15+ gives `public` CREATE to the database owner only.
                    let public = if rights == Rights::Migrate {
                        vec![format!("GRANT ALL ON SCHEMA public TO {r}")]
                    } else {
                        schema_grants("public", &r, rights, true)
                    };
                    out.extend(public.into_iter().map(|s| AdminStmt::at(&inside, s)));
                    out
                }
                (None, None) => Vec::new(),
            },
            GrantTarget::Sibling { name, home } => {
                let at = home.clone();
                schema_grants(&q(name.as_str()), &r, rights, false)
                    .into_iter()
                    .map(|s| AdminStmt::at(&at, s))
                    .collect()
            }
            GrantTarget::ExtensionSchema(schema) => vec![AdminStmt::server_stmt(format!(
                "GRANT USAGE ON SCHEMA {} TO {r}",
                q(schema)
            ))],
        })
    }

    fn defaults_sql(&self, grant: &Grant, to: &ServerAccount) -> Vec<AdminStmt> {
        let Some((schema, at, own)) = object_home(grant) else {
            return Vec::new();
        };
        schema_defaults(&q(&schema), &q(&to.user), grant.rights, own)
            .into_iter()
            .map(|s| AdminStmt::at(&at, s))
            .collect()
    }

    /// Only what the running login holds with grant option: a table another
    /// login made would fail an `ON ALL TABLES` grant with 42501; that login
    /// grants its own. `regprocedure` reads back as the same routine.
    fn grantable_sql(&self, grant: &Grant, except: &[String]) -> Option<AdminQuery> {
        let (schema, at, own) = object_home(grant)?;
        let read_only = grant.rights == Rights::Read;
        let table_check = if read_only {
            "SELECT WITH GRANT OPTION"
        } else {
            "SELECT WITH GRANT OPTION, INSERT WITH GRANT OPTION, \
             UPDATE WITH GRANT OPTION, DELETE WITH GRANT OPTION"
        };
        let relkinds = if read_only {
            "'r', 'p', 'v', 'm', 'f'"
        } else {
            "'r', 'p', 'v', 'm', 'f', 'S'"
        };
        let mut sql = format!(
            "SELECT {RELATION_KIND}, \
               pg_catalog.quote_ident(n.nspname) || '.' || pg_catalog.quote_ident(c.relname), \
               ''::text FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = $1 AND c.relkind IN ({relkinds}){} \
               AND CASE WHEN c.relkind = 'S' THEN has_sequence_privilege(c.oid, \
                 'USAGE WITH GRANT OPTION, SELECT WITH GRANT OPTION, UPDATE WITH GRANT OPTION') \
               ELSE has_table_privilege(c.oid, '{table_check}') END",
            not_in("c.relname::text", except.len(), 2)
        );
        if own {
            sql.push_str(
                " UNION ALL SELECT 'routine', p.oid::regprocedure::text, '' \
                 FROM pg_catalog.pg_proc p \
                 JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
                 WHERE n.nspname = $1 AND p.prokind <> 'p' \
                   AND has_function_privilege(p.oid, 'EXECUTE WITH GRANT OPTION')",
            );
        }
        sql.push_str(" ORDER BY 1, 2");
        Some(AdminQuery {
            at,
            stmt: CompiledStatement::with_text(
                sql,
                std::iter::once(schema).chain(except.iter().cloned()),
            ),
        })
    }

    /// Rows only: TRIGGER, TRUNCATE or REFERENCES would let tenant SQL act
    /// when another login writes these tables.
    fn object_grants_sql(
        &self,
        grant: &Grant,
        to: &ServerAccount,
        rows: &[(String, String, String)],
    ) -> Vec<String> {
        let r = q(&to.user);
        let of = |kind: &str| -> Vec<&str> {
            rows.iter()
                .filter(|(k, _, _)| k == kind)
                .map(|(_, name, _)| name.as_str())
                .collect()
        };
        let table_rights = if grant.rights == Rights::Read {
            "SELECT"
        } else {
            TABLE_RIGHTS
        };
        [
            ("table", format!("{table_rights} ON TABLE")),
            ("sequence", format!("{SEQUENCE_RIGHTS} ON SEQUENCE")),
            ("routine", "EXECUTE ON ROUTINE".to_owned()),
        ]
        .into_iter()
        .filter_map(|(kind, what)| {
            let names = of(kind);
            (!names.is_empty()).then(|| format!("GRANT {what} {} TO {r}", names.join(", ")))
        })
        .collect()
    }

    /// One read, as it runs on every scoped pool build.
    fn schema_readiness_sql(
        &self,
        login: &Login,
        schema: &str,
    ) -> Result<CompiledStatement, NoSchemaScope> {
        Ok(CompiledStatement::with_text(
            "SELECT CASE \
               WHEN NOT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = $1) \
                 THEN 'ensure' \
               WHEN NOT has_schema_privilege($1, $2, 'USAGE') THEN 'ensure' \
               WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_default_acl d \
                 JOIN pg_catalog.pg_namespace n ON n.oid = d.defaclnamespace \
                 CROSS JOIN LATERAL aclexplode(d.defaclacl) a \
                 JOIN pg_catalog.pg_roles g ON g.oid = a.grantee \
                 JOIN pg_catalog.pg_roles me ON me.oid = d.defaclrole \
                 WHERE me.rolname = current_user AND n.nspname = $2 \
                   AND d.defaclobjtype = 'r' AND g.rolname = $1) THEN 'ready' \
               ELSE 'cover' END",
            [login.name().as_str().to_owned(), schema.to_owned()],
        ))
    }

    fn revoke_sql(
        &self,
        _caps: &ServerCaps,
        on: &GrantTarget,
        from: &ServerAccount,
    ) -> Result<Vec<AdminStmt>, NoSchemaScope> {
        let r = q(&from.user);
        Ok(match on {
            GrantTarget::Own(scope) => match (scope.schema_parts(), scope.db()) {
                (Some((_, schema)), _) => schema_revokes(&q(schema), &r)
                    .into_iter()
                    .map(AdminStmt::server_stmt)
                    .collect(),
                (None, Some(db)) => {
                    let inside = At::Database(db.clone());
                    let mut out: Vec<AdminStmt> = schema_revokes("public", &r)
                        .into_iter()
                        .map(|s| AdminStmt::at(&inside, s))
                        .collect();
                    out.push(AdminStmt::server_stmt(format!(
                        "REVOKE ALL ON DATABASE {} FROM {r}",
                        q(db.as_str())
                    )));
                    out
                }
                (None, None) => Vec::new(),
            },
            GrantTarget::Sibling { name, home } => {
                let at = home.clone();
                schema_revokes(&q(name.as_str()), &r)
                    .into_iter()
                    .map(|s| AdminStmt::at(&at, s))
                    .collect()
            }
            GrantTarget::ExtensionSchema(schema) => vec![AdminStmt::server_stmt(format!(
                "REVOKE USAGE ON SCHEMA {} FROM {r}",
                q(schema)
            ))],
        })
    }

    fn grants_on_sql(
        &self,
        _caps: &ServerCaps,
        on: &GrantTarget,
    ) -> Result<AdminQuery, NoSchemaScope> {
        let schema_query = |at: At, schema: &str| AdminQuery {
            at,
            stmt: CompiledStatement::with_text(
                format!(
                    "SELECT {GRANTEE}, o.kind, o.object, a.privilege_type::text FROM ( \
                       SELECT 'schema'::text AS kind, n.nspname::text AS object, \
                         n.nspacl AS acl, n.nspowner AS owner \
                         FROM pg_catalog.pg_namespace n WHERE n.nspname = $1 \
                       UNION ALL SELECT {RELATION_KIND}, n.nspname || '.' || c.relname, \
                         c.relacl, c.relowner FROM pg_catalog.pg_class c \
                         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                         WHERE n.nspname = $1 \
                       UNION ALL SELECT 'routine', {ROUTINE_NAME}, p.proacl, p.proowner \
                         FROM pg_catalog.pg_proc p \
                         JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
                         WHERE n.nspname = $1 \
                       UNION ALL SELECT 'default', {DEFAULT_NAME}, d.defaclacl, d.defaclrole \
                         FROM pg_catalog.pg_default_acl d \
                         JOIN pg_catalog.pg_namespace n ON n.oid = d.defaclnamespace \
                         WHERE n.nspname = $1 \
                     ) o CROSS JOIN LATERAL aclexplode(o.acl) a \
                     WHERE a.grantee <> o.owner ORDER BY 1, 2, 3, 4"
                ),
                [schema.to_owned()],
            ),
        };
        Ok(match on {
            GrantTarget::Own(scope) => match (scope.schema_parts(), scope.db()) {
                (Some((_, schema)), _) => schema_query(At::Server, schema),
                (_, db) => AdminQuery {
                    at: At::Server,
                    stmt: CompiledStatement::with_text(
                        format!(
                            "SELECT {GRANTEE}, 'database'::text, d.datname::text, \
                             a.privilege_type::text FROM pg_catalog.pg_database d \
                             CROSS JOIN LATERAL aclexplode(d.datacl) a \
                             WHERE d.datname = $1 AND a.grantee <> d.datdba ORDER BY 1, 2, 3, 4"
                        ),
                        [db.map_or_else(String::new, |d| d.as_str().to_owned())],
                    ),
                },
            },
            GrantTarget::Sibling { name, home } => schema_query(home.clone(), name.as_str()),
            GrantTarget::ExtensionSchema(schema) => schema_query(At::Server, schema),
        })
    }

    /// Role attributes must all be false and memberships empty: NOINHERIT
    /// does not stop `SET ROLE`.
    fn held_grants_sql(&self, _caps: &ServerCaps, login: &Login) -> CompiledStatement {
        held_grants(login, false)
    }

    fn held_grantors_sql(&self, login: &Login) -> Option<CompiledStatement> {
        Some(held_grants(login, true))
    }

    fn as_role_sql(&self, role: &str, sql: &str) -> Option<String> {
        Some(format!("SET ROLE {}; {sql}; RESET ROLE;", q(role)))
    }

    /// Through PUBLIC and group roles too.
    fn effective_reach_sql(&self, _caps: &ServerCaps, login: &Login) -> CompiledStatement {
        CompiledStatement::with_text(
            format!(
                "SELECT 'database', d.datname::text, p \
                   FROM pg_catalog.pg_database d, unnest(ARRAY['CONNECT', 'CREATE', 'TEMP']) p \
                   WHERE NOT d.datistemplate AND has_database_privilege($1::name, d.oid, p) \
                 UNION ALL SELECT 'schema', n.nspname::text, p \
                   FROM pg_catalog.pg_namespace n, unnest(ARRAY['USAGE', 'CREATE']) p \
                   WHERE {USER_SCHEMA} AND has_schema_privilege($1::name, n.oid, p) \
                 ORDER BY 1, 2, 3"
            ),
            [login.name().as_str().to_owned()],
        )
    }

    /// Postgres has no definer on views or triggers; a `SECURITY DEFINER`
    /// function runs as its owner.
    fn foreign_definers_sql(&self, db: &DbIdent, logins: &[Login]) -> AdminQuery {
        let owner = "pg_catalog.pg_get_userbyid(p.proowner)::text";
        AdminQuery {
            at: At::Database(db.clone()),
            stmt: CompiledStatement::with_text(
                format!(
                    "SELECT 'routine', p.oid::regprocedure::text, {owner} \
                     FROM pg_catalog.pg_proc p \
                     JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
                     WHERE p.prosecdef AND {USER_SCHEMA}{} ORDER BY 2",
                    not_in(owner, logins.len(), 1)
                ),
                names(logins),
            ),
        }
    }

    /// `DROP ROLE` needs `DROP OWNED` in each database listed, and no
    /// database owned by it.
    fn definers_of_sql(&self, login: &Login) -> CompiledStatement {
        CompiledStatement::with_text(
            "WITH r AS (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = $1) \
             SELECT DISTINCT 'database', d.datname::text, \
               CASE WHEN d.datname = current_database() THEN 'here' ELSE '' END \
               FROM pg_catalog.pg_shdepend s \
               JOIN pg_catalog.pg_database d ON d.oid = s.dbid \
               WHERE s.refclassid = 'pg_catalog.pg_authid'::regclass \
                 AND s.refobjid = (SELECT oid FROM r) \
             UNION SELECT 'owner', d.datname::text, ''::text FROM pg_catalog.pg_database d \
               WHERE d.datdba = (SELECT oid FROM r) \
             ORDER BY 1, 2",
            [login.name().as_str().to_owned()],
        )
    }

    /// Extension members are left out: their owner is the extension's. So
    /// are sequences a column owns and multiranges: they follow their
    /// table or range. Names quoted, kinds as `ALTER <kind>` spells them.
    fn foreign_owners_sql(&self, logins: &[Login]) -> Option<CompiledStatement> {
        let n = logins.len();
        let ext = |class: &str, oid: &str| {
            format!(
                "NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend e \
                 WHERE e.classid = '{class}'::regclass AND e.objid = {oid} AND e.deptype = 'e')"
            )
        };
        let owner = |col: &str| format!("pg_catalog.pg_get_userbyid({col})::text");
        let qn = |a: &str, b: &str| {
            format!("pg_catalog.quote_ident({a}) || '.' || pg_catalog.quote_ident({b})")
        };
        Some(CompiledStatement::with_text(
            format!(
                "SELECT 'schema', pg_catalog.quote_ident(n.nspname), {} \
                   FROM pg_catalog.pg_namespace n \
                   WHERE {USER_SCHEMA} AND n.nspname <> 'public'{} \
                 UNION ALL SELECT CASE c.relkind WHEN 'v' THEN 'view' \
                     WHEN 'm' THEN 'materialized view' WHEN 'S' THEN 'sequence' \
                     WHEN 'f' THEN 'foreign table' ELSE 'table' END, {}, {} \
                   FROM pg_catalog.pg_class c \
                   JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                   WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S') AND {USER_SCHEMA} \
                     AND {} AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend a \
                       WHERE a.classid = 'pg_catalog.pg_class'::regclass AND a.objid = c.oid \
                         AND a.refclassid = 'pg_catalog.pg_class'::regclass \
                         AND a.deptype IN ('a', 'i')){} \
                 UNION ALL SELECT 'routine', p.oid::regprocedure::text, {} \
                   FROM pg_catalog.pg_proc p \
                   JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
                   WHERE {USER_SCHEMA} AND {}{} \
                 UNION ALL SELECT CASE t.typtype WHEN 'd' THEN 'domain' ELSE 'type' END, {}, {} \
                   FROM pg_catalog.pg_type t \
                   JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
                   WHERE {USER_SCHEMA} AND t.typtype IN ('d', 'e', 'r') AND {}{} \
                 ORDER BY 1, 2",
                owner("n.nspowner"),
                not_in(&owner("n.nspowner"), n, 1),
                qn("n.nspname", "c.relname"),
                owner("c.relowner"),
                ext("pg_catalog.pg_class", "c.oid"),
                not_in(&owner("c.relowner"), n, n + 1),
                owner("p.proowner"),
                ext("pg_catalog.pg_proc", "p.oid"),
                not_in(&owner("p.proowner"), n, 2 * n + 1),
                qn("n.nspname", "t.typname"),
                owner("t.typowner"),
                ext("pg_catalog.pg_type", "t.oid"),
                not_in(&owner("t.typowner"), n, 3 * n + 1),
            ),
            (0..4).flat_map(|_| names(logins)),
        ))
    }

    /// Extension members too: `DROP OWNED` takes them as well.
    fn owned_by_sql(&self, login: &Login) -> Option<CompiledStatement> {
        Some(CompiledStatement::with_text(
            "WITH r AS (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = $1) \
             SELECT 'schema', n.nspname::text, ''::text FROM pg_catalog.pg_namespace n \
               WHERE n.nspowner = (SELECT oid FROM r) \
             UNION ALL SELECT 'relation', n.nspname || '.' || c.relname, '' \
               FROM pg_catalog.pg_class c \
               JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
               WHERE c.relowner = (SELECT oid FROM r) \
                 AND c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S') \
             UNION ALL SELECT 'routine', p.oid::regprocedure::text, '' \
               FROM pg_catalog.pg_proc p WHERE p.proowner = (SELECT oid FROM r) \
             UNION ALL SELECT 'type', n.nspname || '.' || t.typname, '' \
               FROM pg_catalog.pg_type t \
               JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
               WHERE t.typowner = (SELECT oid FROM r) AND t.typtype IN ('d', 'e', 'r', 'm') \
             ORDER BY 1, 2",
            [login.name().as_str().to_owned()],
        ))
    }

    /// `public` is PUBLIC to `has_*_privilege`.
    fn writable_by_sql(&self, who: Grantee<'_>) -> Option<CompiledStatement> {
        let name = match who {
            Grantee::Public => "public".to_owned(),
            Grantee::Account(a) => a.user.clone(),
        };
        Some(CompiledStatement::with_text(
            "SELECT 'database'::text, current_database()::text, 'TEMPORARY'::text \
               WHERE has_database_privilege($1, current_database(), 'TEMP') \
             UNION ALL SELECT 'schema', n.nspname::text, 'CREATE' \
               FROM pg_catalog.pg_namespace n WHERE has_schema_privilege($1, n.oid, 'CREATE') \
             ORDER BY 1, 2",
            [name],
        ))
    }

    /// Per database: run it in each one [`Self::definers_of_sql`] lists.
    fn drop_owned_sql(&self, login: &Login) -> Option<String> {
        Some(format!("DROP OWNED BY {}", q(login.name().as_str())))
    }

    fn takeover_sql(&self, login: &Login) -> Option<CompiledStatement> {
        Some(CompiledStatement::with_text(
            "SELECT d.datname::text, \
                    (pg_catalog.pg_get_userbyid(d.datdba) = $1)::text, \
                    (r.rolsuper OR r.rolcreatedb)::text \
             FROM pg_catalog.pg_database d, pg_catalog.pg_roles r \
             WHERE d.datname = current_database() AND r.rolname = current_user",
            [login.name().as_str().to_owned()],
        ))
    }

    /// Databases and tablespaces the login owns move too.
    fn reassign_owned_sql(&self, login: &Login) -> Option<String> {
        Some(format!(
            "REASSIGN OWNED BY {} TO CURRENT_USER",
            q(login.name().as_str())
        ))
    }

    /// PG 16 splits membership into INHERIT and SET; an owner change needs
    /// both on the old owner and SET on the new one.
    fn act_for_sql(&self, caps: &ServerCaps, role: &Login, inherit: bool) -> Option<ActFor> {
        let pg16 = pg_major(&caps.version) >= 16;
        let r = q(role.name().as_str());
        let held = match (inherit, pg16) {
            (true, true) => {
                "pg_has_role(current_user, $1, 'USAGE') \
                             AND pg_has_role(current_user, $1, 'SET')"
            }
            (true, false) => "pg_has_role(current_user, $1, 'USAGE')",
            (false, true) => "pg_has_role(current_user, $1, 'SET')",
            (false, false) => "pg_has_role(current_user, $1, 'MEMBER')",
        };
        let grant = if pg16 {
            let inherit = if inherit { "TRUE" } else { "FALSE" };
            format!("GRANT {r} TO CURRENT_USER WITH INHERIT {inherit}, SET TRUE")
        } else {
            format!("GRANT {r} TO CURRENT_USER")
        };
        Some(ActFor {
            held: CompiledStatement::with_text(
                format!("SELECT CASE WHEN {held} THEN 'yes' ELSE 'no' END"),
                [role.name().as_str().to_owned()],
            ),
            grant,
            revoke: format!("REVOKE {r} FROM CURRENT_USER"),
        })
    }

    fn connect_grant_sql(&self, db: &DbIdent, to: &ServerAccount) -> Option<String> {
        Some(format!(
            "GRANT CONNECT ON DATABASE {} TO {}",
            q(db.as_str()),
            q(&to.user)
        ))
    }

    fn schemas_named_sql(&self, names: &[&str]) -> Option<CompiledStatement> {
        Some(CompiledStatement::with_text(
            format!(
                "SELECT nspname::text FROM pg_catalog.pg_namespace WHERE nspname IN ({}) \
                 ORDER BY 1",
                placeholders(names.len(), Some(1))
            ),
            names.iter().map(|n| (*n).to_owned()),
        ))
    }

    fn reown_sql(&self, kind: &str, object: &str, to: Option<&Login>) -> Option<String> {
        let what = owned_kind(kind)?;
        let to = to.map_or_else(|| "CURRENT_USER".to_owned(), |l| q(l.name().as_str()));
        Some(format!("ALTER {what} {object} OWNER TO {to}"))
    }

    fn reown_database_sql(&self, db: &DbIdent) -> Option<String> {
        Some(format!(
            "ALTER DATABASE {} OWNER TO CURRENT_USER",
            q(db.as_str())
        ))
    }

    /// An owner change moves a `SECURITY DEFINER` routine: no rebuild.
    fn definer_source_sql(
        &self,
        _db: &DbIdent,
        _kind: Defined,
        _name: &str,
    ) -> Option<super::logins::Source> {
        None
    }

    fn rebuild_definer_sql(
        &self,
        _kind: Defined,
        _name: &str,
        _row: &super::logins::SourceRow,
    ) -> Option<Rebuild> {
        None
    }

    fn probe_table_sql(&self, name: &str) -> [String; 2] {
        let t = q(name);
        [
            format!("CREATE TABLE {t} (id integer)"),
            format!("DROP TABLE {t}"),
        ]
    }

    fn table_grant_sql(
        &self,
        privileges: &[&str],
        tables: &[String],
        to: &ServerAccount,
    ) -> Vec<String> {
        if tables.is_empty() || privileges.is_empty() {
            return Vec::new();
        }
        vec![format!(
            "GRANT {} ON TABLE {} TO {}",
            privileges.join(", "),
            tables.join(", "),
            q(&to.user)
        )]
    }

    fn table_revoke_sql(
        &self,
        privileges: &[&str],
        tables: &[String],
        from: &ServerAccount,
    ) -> Vec<String> {
        if tables.is_empty() {
            return Vec::new();
        }
        let what = if privileges.is_empty() {
            "ALL".to_owned()
        } else {
            privileges.join(", ")
        };
        vec![format!(
            "REVOKE {what} ON TABLE {} FROM {}",
            tables.join(", "),
            q(&from.user)
        )]
    }
}

/// `(kind, object, privilege)` of what `login` holds, with `grantors` also
/// who may take it back (for a default privilege the role that set it) and
/// the database read.
fn held_grants(login: &Login, grantors: bool) -> CompiledStatement {
    let (by, by_default, none) = if grantors {
        (
            ", pg_catalog.pg_get_userbyid(a.grantor)::text, current_database()::text",
            ", pg_catalog.pg_get_userbyid(d.defaclrole)::text, current_database()::text",
            ", '', ''",
        )
    } else {
        ("", "", "")
    };
    CompiledStatement::with_text(
        format!(
            "WITH r AS (SELECT * FROM pg_catalog.pg_roles WHERE rolname = $1) \
         SELECT 'database', d.datname::text, a.privilege_type::text{by} \
           FROM pg_catalog.pg_database d CROSS JOIN LATERAL aclexplode(d.datacl) a \
           WHERE a.grantee = (SELECT oid FROM r) \
         UNION ALL SELECT 'schema', n.nspname::text, a.privilege_type::text{by} \
           FROM pg_catalog.pg_namespace n CROSS JOIN LATERAL aclexplode(n.nspacl) a \
           WHERE a.grantee = (SELECT oid FROM r) \
         UNION ALL SELECT {RELATION_KIND}, n.nspname || '.' || c.relname, \
           a.privilege_type::text{by} FROM pg_catalog.pg_class c \
           JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
           CROSS JOIN LATERAL aclexplode(c.relacl) a \
           WHERE a.grantee = (SELECT oid FROM r) \
         UNION ALL SELECT 'routine', {ROUTINE_NAME}, a.privilege_type::text{by} \
           FROM pg_catalog.pg_proc p \
           JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
           CROSS JOIN LATERAL aclexplode(p.proacl) a \
           WHERE a.grantee = (SELECT oid FROM r) \
         UNION ALL SELECT 'type', n.nspname || '.' || t.typname, a.privilege_type::text{by} \
           FROM pg_catalog.pg_type t \
           JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
           CROSS JOIN LATERAL aclexplode(t.typacl) a \
           WHERE a.grantee = (SELECT oid FROM r) \
         UNION ALL SELECT 'default', {DEFAULT_NAME}, a.privilege_type::text{by_default} \
           FROM pg_catalog.pg_default_acl d \
           LEFT JOIN pg_catalog.pg_namespace n ON n.oid = d.defaclnamespace \
           CROSS JOIN LATERAL aclexplode(d.defaclacl) a \
           WHERE a.grantee = (SELECT oid FROM r) \
         UNION ALL SELECT 'attribute', x.attr, ''{none} FROM r, LATERAL (VALUES \
           ('superuser', r.rolsuper), ('createrole', r.rolcreaterole), \
           ('createdb', r.rolcreatedb), ('replication', r.rolreplication), \
           ('bypassrls', r.rolbypassrls)) x(attr, held) WHERE x.held \
         UNION ALL SELECT 'member', pg_catalog.pg_get_userbyid(m.roleid)::text, ''{none} \
           FROM pg_catalog.pg_auth_members m WHERE m.member = (SELECT oid FROM r) \
         ORDER BY 1, 2, 3"
        ),
        [login.name().as_str().to_owned()],
    )
}

/// The `ALTER` keyword for an owned-object kind a `foreign_owners_sql`
/// row names; `None` for a kind that follows another object.
fn owned_kind(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "schema" => "SCHEMA",
        "table" => "TABLE",
        "view" => "VIEW",
        "materialized view" => "MATERIALIZED VIEW",
        "sequence" => "SEQUENCE",
        "foreign table" => "FOREIGN TABLE",
        "routine" => "ROUTINE",
        "domain" => "DOMAIN",
        "type" => "TYPE",
        _ => return None,
    })
}
