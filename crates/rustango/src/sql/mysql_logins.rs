//! MySQL and MariaDB logins: accounts at `'%'`, grants on exact database
//! names, and the `mysql.*` / `information_schema` reads behind `check`.

// Half of these wait for the login admin; tests call them all now.
#![cfg_attr(not(test), allow(dead_code))]

use super::logins::{
    has_delete_history, parse_grantee, placeholders, privilege_words, version_at_least, ActFor,
    AdminQuery, AdminStmt, Allowed, At, Defined, Grant, GrantTarget, Grantee, Held, LoginEmitter,
    NoSchemaScope, Object, Planned, Privileges, Rebuild, ServerCaps, Source, SourceRow,
    MARIADB_DB_PRIVILEGES, MYSQL_DB_PRIVILEGES,
};
use super::server::{DatabaseName, DbIdent, Login, LoginPassword, Rights, ServerAccount};
use super::{CompiledStatement, Dialect as _, MySql};
use std::iter;

/// `name` as `GRANT … ON <name>.*` reads it. With `partial_revokes` off
/// `_` is a wildcard there, so it is escaped; on, `_` and `\` are literal.
fn db_pattern(caps: &ServerCaps, name: &str) -> String {
    if caps.partial_revokes {
        name.to_owned()
    } else {
        name.replace('_', "\\_")
    }
}

/// MySQL 8.0.30+: `REVOKE IF EXISTS … IGNORE UNKNOWN USER`.
fn revoke_if_exists(caps: &ServerCaps) -> bool {
    !caps.is_mariadb && version_at_least(&caps.version, (8, 0, 30))
}

/// `'user'@'host'`, as `information_schema` names a grantee.
fn grantee_text(login: &Login) -> String {
    format!("'{}'@'{}'", login.name(), login.host())
}

/// `user@host`, as a `DEFINER` column holds it.
fn definer_text(login: &Login) -> String {
    format!("{}@{}", login.name(), login.host())
}

/// One token of a `CREATE` header: its byte span and whether it is a word.
fn header_tokens(text: &str) -> Vec<(usize, usize, bool)> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        let word = c.is_ascii_alphanumeric() || c == b'_' || c == b'$';
        if matches!(c, b'`' | b'\'' | b'"') {
            // A quoted name or string; a doubled quote stays inside it.
            i += 1;
            while i < b.len() {
                if b[i] == b'\\' && c != b'`' {
                    i += 2;
                    continue;
                }
                if b[i] == c {
                    if b.get(i + 1) == Some(&c) {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i = (i + 1).min(b.len());
        } else if word {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$') {
                i += 1;
            }
        } else {
            i += 1;
        }
        out.push((start, i, word));
    }
    out
}

/// `create` without its `DEFINER = …` clause. Only the header, up to the
/// object kind, is read, so a body that names a definer is never touched.
/// `None` when no kind keyword ends the header.
pub(crate) fn strip_definer(create: &str) -> Option<String> {
    const KINDS: [&str; 5] = ["VIEW", "PROCEDURE", "FUNCTION", "TRIGGER", "EVENT"];
    let tokens = header_tokens(create);
    let is = |k: usize, w: &str| {
        tokens
            .get(k)
            .is_some_and(|&(s, e, _)| create[s..e].eq_ignore_ascii_case(w))
    };
    let mut cut = None;
    for k in 0..tokens.len() {
        if tokens[k].2 && KINDS.iter().any(|w| is(k, w)) {
            let Some((from, to)) = cut else {
                return Some(create.to_owned());
            };
            let tail = create[to..].trim_start();
            return Some(format!("{}{tail}", &create[..from]));
        }
        if cut.is_none() && is(k, "DEFINER") && is(k + 1, "=") {
            // `user@host`, either part quoted or not, or `CURRENT_USER[()]`.
            let mut end = k + 2;
            if is(end, "CURRENT_USER") {
                end += 1;
                if is(end, "(") && is(end + 1, ")") {
                    end += 2;
                }
            } else {
                end += 1;
                if is(end, "@") {
                    end += 2;
                }
            }
            let to = tokens.get(end - 1)?.1;
            cut = Some((tokens[k].0, to));
        }
    }
    None
}

/// What `ALL` on the own database holds.
fn own_db_privileges(caps: &ServerCaps) -> Vec<&'static str> {
    let extra: &[&'static str] = if has_delete_history(&caps.version) {
        MARIADB_DB_PRIVILEGES
    } else {
        &[]
    };
    MYSQL_DB_PRIVILEGES.iter().chain(extra).copied().collect()
}

/// The database a grant of `target` is on.
fn target_db(target: &GrantTarget) -> Result<&str, NoSchemaScope> {
    match target {
        GrantTarget::Own(scope) => scope.db().map(DbIdent::as_str).ok_or(NoSchemaScope),
        GrantTarget::Sibling { name, .. } => Ok(name.as_str()),
        GrantTarget::ExtensionSchema(_) => Err(NoSchemaScope),
    }
}

/// Every object kind that runs as a definer, as `(kind expression, view,
/// name column, schema column)`. Routines say `procedure` or `function`.
const DEFINED: [(&str, &str, &str, &str); 4] = [
    ("'view'", "VIEWS", "TABLE_NAME", "TABLE_SCHEMA"),
    (
        "LOWER(ROUTINE_TYPE)",
        "ROUTINES",
        "ROUTINE_NAME",
        "ROUTINE_SCHEMA",
    ),
    ("'trigger'", "TRIGGERS", "TRIGGER_NAME", "TRIGGER_SCHEMA"),
    ("'event'", "EVENTS", "EVENT_NAME", "EVENT_SCHEMA"),
];

impl LoginEmitter for MySql {
    /// MariaDB has no `partial_revokes`: no row, so off.
    fn caps_sql(&self) -> &'static str {
        "SHOW VARIABLES WHERE Variable_name IN \
         ('version', 'partial_revokes', 'log_bin', 'log_bin_trust_function_creators')"
    }

    fn caps(&self, settings: &[(String, String)]) -> ServerCaps {
        let version = ServerCaps::setting(settings, "version")
            .unwrap_or_default()
            .to_owned();
        let is_mariadb = super::mysql::is_mariadb(&version);
        ServerCaps {
            dual_passwords: !is_mariadb && version_at_least(&version, (8, 0, 14)),
            system_user: !is_mariadb && version_at_least(&version, (8, 0, 16)),
            is_mariadb,
            partial_revokes: ServerCaps::on(settings, "partial_revokes"),
            log_bin: ServerCaps::on(settings, "log_bin"),
            log_bin_trust_function_creators: ServerCaps::on(
                settings,
                "log_bin_trust_function_creators",
            ),
            version,
        }
    }

    /// Needs SELECT on `mysql.user`; callers treat a refusal as unknown.
    fn login_exists_sql(&self, login: &Login) -> CompiledStatement {
        CompiledStatement::with_text(
            "SELECT count(*) FROM mysql.user WHERE User = ? AND Host = ?",
            [login.name().as_str().to_owned(), login.host().to_owned()],
        )
    }

    /// The account is identifier-quoted, so only the password is a
    /// literal; `admin_session_sql` pins its escaping.
    fn create_login_sql(&self, login: &Login, password: &LoginPassword) -> String {
        format!(
            "CREATE USER {} IDENTIFIED BY {}",
            self.account(login),
            self.quote_literal(password.expose())
        )
    }

    fn ensure_login_sql(&self, login: &Login, password: &LoginPassword) -> String {
        format!(
            "CREATE USER IF NOT EXISTS {} IDENTIFIED BY {}",
            self.account(login),
            self.quote_literal(password.expose())
        )
    }

    fn alter_login_password_sql(
        &self,
        caps: &ServerCaps,
        login: &Login,
        password: &LoginPassword,
        retain: bool,
    ) -> String {
        let retain = if retain && caps.dual_passwords && !caps.is_mariadb {
            " RETAIN CURRENT PASSWORD"
        } else {
            ""
        };
        format!(
            "ALTER USER {} IDENTIFIED BY {}{retain}",
            self.account(login),
            self.quote_literal(password.expose())
        )
    }

    fn discard_old_password_sql(&self, caps: &ServerCaps, login: &Login) -> Option<String> {
        (caps.dual_passwords && !caps.is_mariadb)
            .then(|| format!("ALTER USER {} DISCARD OLD PASSWORD", self.account(login)))
    }

    fn drop_login_sql(&self, login: &Login) -> String {
        format!("DROP USER IF EXISTS {}", self.account(login))
    }

    fn disable_login_sql(&self, login: &Login) -> String {
        format!("ALTER USER {} ACCOUNT LOCK", self.account(login))
    }

    /// No role is active at login, whatever is granted later.
    fn login_options_sql(&self, caps: &ServerCaps, login: &Login) -> Vec<String> {
        let account = self.account(login);
        vec![
            if caps.is_mariadb {
                format!("SET DEFAULT ROLE NONE FOR {account}")
            } else {
                format!("ALTER USER {account} DEFAULT ROLE NONE")
            },
            format!("ALTER USER {account} ACCOUNT UNLOCK"),
        ]
    }

    /// The server-wide rights decide it.
    fn tenant_rights_sql(&self, _db: &DatabaseName, _login: &Login) -> Option<CompiledStatement> {
        None
    }

    /// Never waits; one row, `1` when taken.
    fn login_lock_sql(&self, login: &Login) -> CompiledStatement {
        CompiledStatement::with_text(
            "SELECT CAST(GET_LOCK(CONCAT('rgo_login:', ?), 0) AS CHAR)",
            [login.name().as_str().to_owned()],
        )
    }

    fn login_unlock_sql(&self, login: &Login) -> CompiledStatement {
        CompiledStatement::with_text(
            "SELECT CAST(RELEASE_LOCK(CONCAT('rgo_login:', ?)) AS CHAR)",
            [login.name().as_str().to_owned()],
        )
    }

    /// A `db.*` grant row holds the pattern; finer rows the plain name.
    /// The own database under a migrator gets table rights only: MySQL
    /// cannot narrow a database grant by table, and the ledger stays read-only.
    fn planned(&self, caps: &ServerCaps, grant: &Grant) -> Planned {
        let Ok(db) = target_db(&grant.on) else {
            return Planned::default();
        };
        let own = matches!(grant.on, GrantTarget::Own(_));
        let migrate = grant.rights == Rights::Migrate;
        let inside = || Object::Inside(db.to_owned());
        let allowed = if own && !migrate {
            let rows = Privileges::Only(grant.rights.privileges().to_vec());
            vec![Allowed::new(&["table", "column"], inside(), rows)]
        } else {
            let on_db = if own {
                own_db_privileges(caps)
            } else {
                grant.rights.privileges().to_vec()
            };
            let mut out = vec![Allowed::new(
                &["database"],
                Object::Named(db_pattern(caps, db)),
                Privileges::Only(on_db),
            )
            .required()];
            if migrate {
                let finer = &["table", "column", "function", "procedure"];
                out.push(Allowed::new(finer, inside(), Privileges::Any));
            }
            out
        };
        Planned {
            allowed,
            reach: vec![db.to_owned()],
            tables_in: Some(db.to_owned()),
            home: At::Server,
        }
    }

    /// Objects are quoted from the row's parts; privileges are catalog words.
    fn revoke_held_sql(&self, caps: &ServerCaps, held: &Held, from: Grantee<'_>) -> Vec<String> {
        let Grantee::Account(account) = from else {
            return Vec::new();
        };
        let g = self.grantee(account);
        let o = held.object.as_str();
        let q = |n: &str| self.quote_ident(n);
        let other = |o: &str| {
            o.rsplit_once('@').map(|(user, host)| {
                self.grantee(&ServerAccount {
                    user: user.to_owned(),
                    host: Some(host.to_owned()),
                })
            })
        };
        let sql = match held.kind.as_str() {
            "role" => other(o).map(|r| format!("REVOKE {r} FROM {g}")),
            "proxy" => other(o).map(|r| format!("REVOKE PROXY ON {r} FROM {g}")),
            "default_role" if caps.is_mariadb => Some(format!("SET DEFAULT ROLE NONE FOR {g}")),
            "default_role" => Some(format!("ALTER USER {g} DEFAULT ROLE NONE")),
            kind => {
                let Some(words) = privilege_words(&held.privilege) else {
                    return Vec::new();
                };
                let p = words.join(", ");
                match (kind, o.splitn(3, '.').collect::<Vec<_>>().as_slice()) {
                    ("database", _) => Some(format!("REVOKE {p} ON {}.* FROM {g}", q(o))),
                    ("global", _) => Some(format!("REVOKE {p} ON *.* FROM {g}")),
                    ("table", [d, t]) => Some(format!("REVOKE {p} ON {}.{} FROM {g}", q(d), q(t))),
                    ("column", [d, t, c]) => {
                        let cols: Vec<String> =
                            words.iter().map(|w| format!("{w} ({})", q(c))).collect();
                        Some(format!(
                            "REVOKE {} ON {}.{} FROM {g}",
                            cols.join(", "),
                            q(d),
                            q(t)
                        ))
                    }
                    ("function" | "procedure", [d, r]) => Some(format!(
                        "REVOKE {p} ON {} {}.{} FROM {g}",
                        kind.to_uppercase(),
                        q(d),
                        q(r)
                    )),
                    _ => None,
                }
            }
        };
        sql.into_iter().collect()
    }

    fn account_of(&self, grantee: &str) -> Option<ServerAccount> {
        parse_grantee(grantee)
    }

    /// The own database's `Migrate` is what `ALL` holds; a sibling gets
    /// exactly its rights' list.
    fn grant_sql(
        &self,
        caps: &ServerCaps,
        grant: &Grant,
        to: &ServerAccount,
    ) -> Result<Vec<AdminStmt>, NoSchemaScope> {
        let db = target_db(&grant.on)?;
        let own = matches!(grant.on, GrantTarget::Own(_));
        let privileges: Vec<&str> = match (own, grant.rights) {
            (true, Rights::Migrate) => own_db_privileges(caps),
            // The migrator grants rows per table (`Ledger::grant_rows`).
            (true, _) => return Ok(Vec::new()),
            (false, rights) => rights.privileges().to_vec(),
        };
        Ok(vec![AdminStmt::server_stmt(format!(
            "GRANT {} ON {}.* TO {}",
            privileges.join(", "),
            self.quote_ident(&db_pattern(caps, db)),
            self.grantee(to)
        ))])
    }

    /// Database grants cover what anyone makes there later.
    fn defaults_sql(&self, _grant: &Grant, _to: &ServerAccount) -> Vec<AdminStmt> {
        Vec::new()
    }

    /// Grants are database-wide, never per object.
    fn grantable_sql(&self, _grant: &Grant, _except: &[String]) -> Option<AdminQuery> {
        None
    }

    fn object_grants_sql(
        &self,
        _grant: &Grant,
        _to: &ServerAccount,
        _rows: &[(String, String, String)],
    ) -> Vec<String> {
        Vec::new()
    }

    fn schema_readiness_sql(
        &self,
        _login: &Login,
        _schema: &str,
    ) -> Result<CompiledStatement, NoSchemaScope> {
        Err(NoSchemaScope)
    }

    /// Both spellings of the name where the server can skip a missing
    /// grant: one made before `partial_revokes` flipped is in the other.
    fn revoke_sql(
        &self,
        caps: &ServerCaps,
        on: &GrantTarget,
        from: &ServerAccount,
    ) -> Result<Vec<AdminStmt>, NoSchemaScope> {
        let db = target_db(on)?;
        let from = self.grantee(from);
        let pattern = db_pattern(caps, db);
        if !revoke_if_exists(caps) {
            return Ok(vec![AdminStmt::server_stmt(format!(
                "REVOKE ALL PRIVILEGES ON {}.* FROM {from}",
                self.quote_ident(&pattern)
            ))]);
        }
        let mut forms = vec![db.replace('_', "\\_"), db.to_owned()];
        forms.dedup();
        Ok(forms
            .iter()
            .map(|f| {
                AdminStmt::server_stmt(format!(
                    "REVOKE IF EXISTS ALL PRIVILEGES ON {}.* FROM {from} IGNORE UNKNOWN USER",
                    self.quote_ident(f)
                ))
            })
            .collect())
    }

    /// Database rows in either spelling, as stored; GRANT OPTION as rows
    /// of its own, which the caller revokes after the rest.
    fn grants_on_sql(
        &self,
        _caps: &ServerCaps,
        on: &GrantTarget,
    ) -> Result<AdminQuery, NoSchemaScope> {
        let db = target_db(on)?;
        let c = |e: &str| format!("CAST({e} AS CHAR)");
        let escaped = db.replace('_', "\\_");
        Ok(AdminQuery {
            at: At::Server,
            stmt: CompiledStatement::with_text(
                format!(
                    "SELECT {g}, 'database', {s}, {p} FROM information_schema.SCHEMA_PRIVILEGES \
                       WHERE TABLE_SCHEMA IN (?, ?) \
                     UNION SELECT {g}, 'database', {s}, 'GRANT OPTION' \
                       FROM information_schema.SCHEMA_PRIVILEGES \
                       WHERE TABLE_SCHEMA IN (?, ?) AND IS_GRANTABLE = 'YES' \
                     UNION SELECT {g}, 'table', {t}, {p} FROM information_schema.TABLE_PRIVILEGES \
                       WHERE TABLE_SCHEMA = ? \
                     UNION SELECT {g}, 'table', {t}, 'GRANT OPTION' \
                       FROM information_schema.TABLE_PRIVILEGES \
                       WHERE TABLE_SCHEMA = ? AND IS_GRANTABLE = 'YES' \
                     UNION SELECT {g}, 'column', {col}, {p} \
                       FROM information_schema.COLUMN_PRIVILEGES WHERE TABLE_SCHEMA = ? \
                     UNION SELECT {pg}, {rk}, {rn}, {rp} FROM mysql.procs_priv WHERE Db = ? \
                     ORDER BY 1, 2, 3, 4",
                    g = c("GRANTEE"),
                    s = c("TABLE_SCHEMA"),
                    p = c("PRIVILEGE_TYPE"),
                    t = c("CONCAT(TABLE_SCHEMA, '.', TABLE_NAME)"),
                    col = c("CONCAT(TABLE_SCHEMA, '.', TABLE_NAME, '.', COLUMN_NAME)"),
                    pg = c("CONCAT('''', User, '''@''', Host, '''')"),
                    rk = c("LOWER(Routine_type)"),
                    rn = c("CONCAT(Db, '.', Routine_name)"),
                    rp = c("Proc_priv"),
                ),
                [
                    db.to_owned(),
                    escaped.clone(),
                    db.to_owned(),
                    escaped,
                    db.to_owned(),
                    db.to_owned(),
                    db.to_owned(),
                    db.to_owned(),
                ],
            ),
        })
    }

    fn held_grantors_sql(&self, _login: &Login) -> Option<CompiledStatement> {
        None
    }

    fn as_role_sql(&self, _role: &str, _sql: &str) -> Option<String> {
        None
    }

    /// Needs SELECT on `mysql.*`. MariaDB keeps roles in `roles_mapping`
    /// and the default role on `mysql.user`.
    fn held_grants_sql(&self, caps: &ServerCaps, login: &Login) -> CompiledStatement {
        let c = |e: &str| format!("CAST({e} AS CHAR)");
        let (roles, default_role) = if caps.is_mariadb {
            (
                format!(
                    "SELECT 'role', {}, '' FROM mysql.roles_mapping WHERE User = ? AND Host = ?",
                    c("Role")
                ),
                format!(
                    "SELECT 'default_role', {}, '' FROM mysql.user \
                     WHERE User = ? AND Host = ? AND default_role <> ''",
                    c("default_role")
                ),
            )
        } else {
            (
                format!(
                    "SELECT 'role', {}, '' FROM mysql.role_edges WHERE TO_USER = ? AND TO_HOST = ?",
                    c("CONCAT(FROM_USER, '@', FROM_HOST)")
                ),
                format!(
                    "SELECT 'default_role', {}, '' FROM mysql.default_roles \
                     WHERE USER = ? AND HOST = ?",
                    c("CONCAT(DEFAULT_ROLE_USER, '@', DEFAULT_ROLE_HOST)")
                ),
            )
        };
        let sql = format!(
            "SELECT 'database', {}, {} FROM information_schema.SCHEMA_PRIVILEGES WHERE GRANTEE = ? \
             UNION ALL SELECT 'table', {}, {} FROM information_schema.TABLE_PRIVILEGES \
               WHERE GRANTEE = ? \
             UNION ALL SELECT 'column', {}, {} FROM information_schema.COLUMN_PRIVILEGES \
               WHERE GRANTEE = ? \
             UNION ALL SELECT {}, {}, {} FROM mysql.procs_priv WHERE User = ? AND Host = ? \
             UNION ALL SELECT 'global', '*', {} FROM information_schema.USER_PRIVILEGES \
               WHERE GRANTEE = ? AND PRIVILEGE_TYPE <> 'USAGE' \
             UNION ALL {roles} \
             UNION ALL {default_role} \
             UNION ALL SELECT 'proxy', {}, '' FROM mysql.proxies_priv WHERE User = ? AND Host = ? \
             ORDER BY 1, 2, 3",
            c("TABLE_SCHEMA"),
            c("PRIVILEGE_TYPE"),
            c("CONCAT(TABLE_SCHEMA, '.', TABLE_NAME)"),
            c("PRIVILEGE_TYPE"),
            c("CONCAT(TABLE_SCHEMA, '.', TABLE_NAME, '.', COLUMN_NAME)"),
            c("PRIVILEGE_TYPE"),
            c("LOWER(Routine_type)"),
            c("CONCAT(Db, '.', Routine_name)"),
            c("Proc_priv"),
            c("PRIVILEGE_TYPE"),
            c("CONCAT(Proxied_user, '@', Proxied_host)"),
        );
        let (g, u, h) = (
            grantee_text(login),
            login.name().as_str().to_owned(),
            login.host().to_owned(),
        );
        CompiledStatement::with_text(
            sql,
            [
                g.clone(),
                g.clone(),
                g.clone(),
                u.clone(),
                h.clone(),
                g,
                u.clone(),
                h.clone(),
                u.clone(),
                h.clone(),
                u,
                h,
            ],
        )
    }

    /// Database grants match by pattern (literally under `partial_revokes`);
    /// anonymous accounts reach any login from their host.
    fn effective_reach_sql(&self, caps: &ServerCaps, login: &Login) -> CompiledStatement {
        let matches = if caps.partial_revokes {
            "s.SCHEMA_NAME = p.TABLE_SCHEMA"
        } else {
            "s.SCHEMA_NAME LIKE p.TABLE_SCHEMA"
        };
        let anyone = |col: &str| format!("({col} = ? OR {col} LIKE '''''@%')");
        let db_privileges = MYSQL_DB_PRIVILEGES
            .iter()
            .chain(MARIADB_DB_PRIVILEGES)
            .map(|p| self.quote_literal(p))
            .collect::<Vec<_>>()
            .join(", ");
        let g = grantee_text(login);
        CompiledStatement::with_text(
            format!(
                "SELECT 'database', CAST(s.SCHEMA_NAME AS CHAR), CAST(p.PRIVILEGE_TYPE AS CHAR) \
                   FROM information_schema.SCHEMATA s \
                   JOIN information_schema.SCHEMA_PRIVILEGES p ON {matches} \
                   WHERE {} \
                 UNION SELECT 'database', CAST(s.SCHEMA_NAME AS CHAR), \
                   CAST(u.PRIVILEGE_TYPE AS CHAR) \
                   FROM information_schema.SCHEMATA s \
                   JOIN information_schema.USER_PRIVILEGES u ON {} \
                   WHERE u.PRIVILEGE_TYPE IN ({db_privileges}) \
                 ORDER BY 1, 2, 3",
                anyone("p.GRANTEE"),
                anyone("u.GRANTEE"),
            ),
            [g.clone(), g],
        )
    }

    fn foreign_definers_sql(&self, db: &DbIdent, logins: &[Login]) -> AdminQuery {
        let definers: Vec<String> = logins.iter().map(definer_text).collect();
        let mut params = Vec::new();
        let blocks: Vec<String> = DEFINED
            .iter()
            .map(|(kind, view, name, schema)| {
                params.push(db.as_str().to_owned());
                params.extend(definers.iter().cloned());
                let others = if definers.is_empty() {
                    String::new()
                } else {
                    format!(
                        " AND DEFINER NOT IN ({})",
                        placeholders(definers.len(), None)
                    )
                };
                format!(
                    "SELECT CAST({kind} AS CHAR), CAST({name} AS CHAR), CAST(DEFINER AS CHAR) \
                     FROM information_schema.{view} WHERE {schema} = ?{others}"
                )
            })
            .collect();
        AdminQuery {
            at: At::Server,
            stmt: CompiledStatement::with_text(
                format!("{} ORDER BY 1, 2", blocks.join(" UNION ALL ")),
                params,
            ),
        }
    }

    /// `DROP USER` of a definer only warns (4005) and orphans the object.
    fn definers_of_sql(&self, login: &Login) -> CompiledStatement {
        let blocks: Vec<String> = DEFINED
            .iter()
            .map(|(kind, view, name, schema)| {
                format!(
                    "SELECT CAST({kind} AS CHAR), CAST(CONCAT({schema}, '.', {name}) AS CHAR), \
                     CAST(DEFINER AS CHAR) FROM information_schema.{view} WHERE DEFINER = ?"
                )
            })
            .collect();
        CompiledStatement::with_text(
            format!("{} ORDER BY 1, 2", blocks.join(" UNION ALL ")),
            iter::repeat_n(definer_text(login), DEFINED.len()),
        )
    }

    /// MySQL objects have definers, not owners.
    fn foreign_owners_sql(&self, _logins: &[Login]) -> Option<CompiledStatement> {
        None
    }

    fn owned_by_sql(&self, _login: &Login) -> Option<CompiledStatement> {
        None
    }

    /// No PUBLIC: only grants let a login create, and `check` reads those.
    fn writable_by_sql(&self, _who: Grantee<'_>) -> Option<CompiledStatement> {
        None
    }

    /// `DROP USER` drops its grants; it owns nothing.
    fn drop_owned_sql(&self, _login: &Login) -> Option<String> {
        None
    }

    /// Databases and objects have definers, not owners.
    fn takeover_sql(&self, _login: &Login) -> Option<CompiledStatement> {
        None
    }

    fn reassign_owned_sql(&self, _login: &Login) -> Option<String> {
        None
    }

    /// Database grants give the right to connect.
    fn connect_grant_sql(&self, _db: &DbIdent, _to: &ServerAccount) -> Option<String> {
        None
    }

    fn schemas_named_sql(&self, _names: &[&str]) -> Option<CompiledStatement> {
        None
    }

    fn act_for_sql(&self, _caps: &ServerCaps, _role: &Login, _inherit: bool) -> Option<ActFor> {
        None
    }

    fn reown_sql(&self, _kind: &str, _object: &str, _to: Option<&Login>) -> Option<String> {
        None
    }

    fn reown_database_sql(&self, _db: &DbIdent) -> Option<String> {
        None
    }

    /// `SHOW CREATE`, except triggers: prepared statements refuse `SHOW
    /// CREATE TRIGGER`, so their parts come from `information_schema`,
    /// with the definer and the neighbour that keeps their order.
    fn definer_source_sql(&self, db: &DbIdent, kind: Defined, name: &str) -> Option<Source> {
        let full = format!(
            "{}.{}",
            self.quote_ident(db.as_str()),
            self.quote_ident(name)
        );
        let sql = match kind {
            Defined::View => format!("SHOW CREATE VIEW {full}"),
            Defined::Procedure => format!("SHOW CREATE PROCEDURE {full}"),
            Defined::Function => format!("SHOW CREATE FUNCTION {full}"),
            Defined::Event => format!("SHOW CREATE EVENT {full}"),
            Defined::Trigger => {
                let next = |mark: &str, step: &str| {
                    format!(
                        "(SELECT CONCAT('{mark}', o.TRIGGER_NAME) FROM information_schema.TRIGGERS o \
                          WHERE o.TRIGGER_SCHEMA = t.TRIGGER_SCHEMA \
                            AND o.EVENT_OBJECT_TABLE = t.EVENT_OBJECT_TABLE \
                            AND o.ACTION_TIMING = t.ACTION_TIMING \
                            AND o.EVENT_MANIPULATION = t.EVENT_MANIPULATION \
                            AND o.ACTION_ORDER = t.ACTION_ORDER {step} 1)"
                    )
                };
                let stmt = CompiledStatement::with_text(
                    format!(
                        "SELECT CAST(t.EVENT_OBJECT_TABLE AS CHAR), CAST(t.SQL_MODE AS CHAR), \
                           CAST(CONCAT(t.ACTION_TIMING, ' ', t.EVENT_MANIPULATION) AS CHAR), \
                           CAST(t.ACTION_STATEMENT AS CHAR), CAST(t.DEFINER AS CHAR), \
                           CAST(COALESCE({}, {}) AS CHAR) \
                         FROM information_schema.TRIGGERS t \
                         WHERE t.TRIGGER_SCHEMA = ? AND t.TRIGGER_NAME = ?",
                        next("F", "-"),
                        next("P", "+")
                    ),
                    [db.as_str().to_owned(), name.to_owned()],
                );
                return Some(Source { stmt, columns: 6 });
            }
            Defined::Routine => return None,
        };
        let columns = if kind == Defined::View { 4 } else { 6 };
        Some(Source {
            stmt: CompiledStatement::with_text(sql, iter::empty::<String>()),
            columns,
        })
    }

    /// The `DEFINER` clause is cut from the header, so the session that
    /// runs these becomes the definer. Triggers swap under `LOCK TABLES`,
    /// so no write skips them, and keep their place among their siblings.
    fn rebuild_definer_sql(&self, kind: Defined, name: &str, row: &SourceRow) -> Option<Rebuild> {
        let col = |i: usize| row[i].as_deref();
        let mode =
            |i: usize| col(i).map(|m| format!("SET SESSION sql_mode = {}", self.quote_literal(m)));
        let n = self.quote_ident(name);
        let (original, mut stmts, mut restore, mut cleanup) =
            match kind {
                Defined::View => {
                    let original = col(1)?.to_owned();
                    let create = strip_definer(&original)?;
                    let rest = create.get(6..).filter(|_| {
                        create
                            .get(..6)
                            .is_some_and(|c| c.eq_ignore_ascii_case("CREATE"))
                    })?;
                    let stmts = vec![format!("CREATE OR REPLACE{rest}")];
                    (original.clone(), stmts, vec![original], Vec::new())
                }
                Defined::Procedure | Defined::Function | Defined::Event => {
                    let (at, what) = match kind {
                        Defined::Procedure => (2, "PROCEDURE"),
                        Defined::Function => (2, "FUNCTION"),
                        _ => (3, "EVENT"),
                    };
                    let original = col(at)?.to_owned();
                    let create = strip_definer(&original)?;
                    let mut set: Vec<String> = mode(1).into_iter().collect();
                    if kind == Defined::Event {
                        set.extend(col(2).map(|tz| {
                            format!("SET SESSION time_zone = {}", self.quote_literal(tz))
                        }));
                    }
                    let mut stmts = set.clone();
                    stmts.push(format!("DROP {what} IF EXISTS {n}"));
                    stmts.push(create);
                    let mut restore = set;
                    restore.push(original.clone());
                    (original, stmts, restore, Vec::new())
                }
                Defined::Trigger => {
                    let table = self.quote_ident(col(0)?);
                    let order = col(5)
                        .and_then(|o| {
                            let (word, other) = match (o.strip_prefix('F'), o.strip_prefix('P')) {
                                (Some(other), _) => ("FOLLOWS", other),
                                (_, Some(other)) => ("PRECEDES", other),
                                _ => return None,
                            };
                            Some(format!(" {word} {}", self.quote_ident(other)))
                        })
                        .unwrap_or_default();
                    let tail = format!(
                        "TRIGGER {n} {} ON {table} FOR EACH ROW{order} {}",
                        col(2)?,
                        col(3)?
                    );
                    let definer = col(4)
                        .and_then(|d| d.rsplit_once('@'))
                        .map(|(u, h)| {
                            format!(
                                "DEFINER = {}@{} ",
                                self.quote_literal(u),
                                self.quote_literal(h)
                            )
                        })
                        .unwrap_or_default();
                    let original = format!("CREATE {definer}{tail}");
                    let set: Vec<String> = mode(1).into_iter().collect();
                    let mut stmts = set.clone();
                    stmts.extend([
                        format!("LOCK TABLES {table} WRITE"),
                        format!("DROP TRIGGER IF EXISTS {n}"),
                        format!("CREATE {tail}"),
                        "UNLOCK TABLES".to_owned(),
                    ]);
                    let mut restore = set;
                    restore.push(original.clone());
                    (original, stmts, restore, vec!["UNLOCK TABLES".to_owned()])
                }
                Defined::Routine => return None,
            };
        // Back to the server's mode for anything after.
        if stmts.first().is_some_and(|s| s.starts_with("SET SESSION")) {
            let reset = "SET SESSION sql_mode = DEFAULT, time_zone = DEFAULT".to_owned();
            stmts.push(reset.clone());
            restore.push(reset.clone());
            cleanup.push(reset);
        }
        Some(Rebuild {
            original,
            stmts,
            cleanup,
            restore,
        })
    }

    fn probe_table_sql(&self, name: &str) -> [String; 2] {
        let t = self.quote_ident(name);
        [
            format!("CREATE TABLE {t} (id INT)"),
            format!("DROP TABLE {t}"),
        ]
    }

    /// One statement per table: MySQL grants on one table at a time.
    fn table_grant_sql(
        &self,
        privileges: &[&str],
        tables: &[String],
        to: &ServerAccount,
    ) -> Vec<String> {
        if privileges.is_empty() {
            return Vec::new();
        }
        let to = self.grantee(to);
        tables
            .iter()
            .map(|t| format!("GRANT {} ON {t} TO {to}", privileges.join(", ")))
            .collect()
    }

    fn table_revoke_sql(
        &self,
        privileges: &[&str],
        tables: &[String],
        from: &ServerAccount,
    ) -> Vec<String> {
        let what = if privileges.is_empty() {
            "ALL PRIVILEGES".to_owned()
        } else {
            privileges.join(", ")
        };
        let from = self.grantee(from);
        tables
            .iter()
            .map(|t| format!("REVOKE {what} ON {t} FROM {from}"))
            .collect()
    }
}
