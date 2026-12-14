//! MySQL and MariaDB logins: accounts at `'%'`, grants on exact database
//! names, and the `mysql.*` / `information_schema` reads behind `check`.

// Half of these wait for the login admin; tests call them all now.
#![cfg_attr(not(test), allow(dead_code))]

use super::logins::{
    has_delete_history, placeholders, version_at_least, AdminQuery, AdminStmt, At, Grant,
    GrantTarget, LoginEmitter, NoSchemaScope, PlannedNames, ServerCaps, MARIADB_DB_PRIVILEGES,
    MYSQL_DB_PRIVILEGES,
};
use super::server::{DatabaseName, DbIdent, Login, LoginPassword, Rights, ServerAccount};
use super::{CompiledStatement, Dialect as _, MySql};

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

/// The database a grant of `target` is on.
fn target_db(target: &GrantTarget) -> Result<&str, NoSchemaScope> {
    match target {
        GrantTarget::Own(scope) => scope.db().map(DbIdent::as_str).ok_or(NoSchemaScope),
        GrantTarget::Sibling { name, .. } => Ok(name.as_str()),
    }
}

/// Every object kind that runs as a definer, as `(kind, name, schema column)`.
const DEFINED: [(&str, &str, &str, &str); 4] = [
    ("view", "VIEWS", "TABLE_NAME", "TABLE_SCHEMA"),
    ("routine", "ROUTINES", "ROUTINE_NAME", "ROUTINE_SCHEMA"),
    ("trigger", "TRIGGERS", "TRIGGER_NAME", "TRIGGER_SCHEMA"),
    ("event", "EVENTS", "EVENT_NAME", "EVENT_SCHEMA"),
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

    /// No role is active at login, whatever is granted later.
    fn login_options_sql(&self, caps: &ServerCaps, login: &Login) -> Vec<String> {
        let account = self.account(login);
        vec![if caps.is_mariadb {
            format!("SET DEFAULT ROLE NONE FOR {account}")
        } else {
            format!("ALTER USER {account} DEFAULT ROLE NONE")
        }]
    }

    /// The server-wide rights decide it.
    fn tenant_rights_sql(&self, _db: &DatabaseName, _login: &Login) -> Option<CompiledStatement> {
        None
    }

    /// Waits up to 30 s; one row, `1` when taken.
    fn login_lock_sql(&self, login: &Login) -> CompiledStatement {
        CompiledStatement::with_text(
            "SELECT CAST(GET_LOCK(CONCAT('rgo_login:', ?), 30) AS CHAR)",
            [login.name().as_str().to_owned()],
        )
    }

    fn login_unlock_sql(&self, login: &Login) -> CompiledStatement {
        CompiledStatement::with_text(
            "SELECT CAST(RELEASE_LOCK(CONCAT('rgo_login:', ?)) AS CHAR)",
            [login.name().as_str().to_owned()],
        )
    }

    fn current_account_sql(&self) -> &'static str {
        "SELECT CAST(SUBSTRING_INDEX(CURRENT_USER(), '@', 1) AS CHAR), \
         CAST(SUBSTRING_INDEX(CURRENT_USER(), '@', -1) AS CHAR)"
    }

    /// A `db.*` grant row holds the pattern; finer rows the plain name.
    fn planned_names(&self, caps: &ServerCaps, on: &GrantTarget) -> PlannedNames {
        let Ok(db) = target_db(on) else {
            return PlannedNames::default();
        };
        PlannedNames {
            held: vec![db_pattern(caps, db)],
            containers: vec![db.to_owned()],
            reach: Vec::new(),
        }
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
        let own_migrate =
            matches!(grant.on, GrantTarget::Own(_)) && grant.rights == Rights::Migrate;
        let privileges: Vec<&str> = if own_migrate {
            let extra: &[&str] = if has_delete_history(&caps.version) {
                MARIADB_DB_PRIVILEGES
            } else {
                &[]
            };
            MYSQL_DB_PRIVILEGES.iter().chain(extra).copied().collect()
        } else {
            grant.rights.privileges().to_vec()
        };
        Ok(vec![AdminStmt::server_stmt(format!(
            "GRANT {} ON {}.* TO {}",
            privileges.join(", "),
            self.quote_ident(&db_pattern(caps, db)),
            self.grantee(to)
        ))])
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

    fn grants_on_sql(
        &self,
        _caps: &ServerCaps,
        on: &GrantTarget,
    ) -> Result<AdminQuery, NoSchemaScope> {
        let db = target_db(on)?;
        Ok(AdminQuery {
            at: At::Server,
            stmt: CompiledStatement::with_text(
                "SELECT DISTINCT CAST(User AS CHAR), CAST(Host AS CHAR) FROM ( \
                   SELECT User, Host FROM mysql.db WHERE Db IN (?, ?) \
                   UNION ALL SELECT User, Host FROM mysql.tables_priv WHERE Db = ? \
                   UNION ALL SELECT User, Host FROM mysql.columns_priv WHERE Db = ? \
                   UNION ALL SELECT User, Host FROM mysql.procs_priv WHERE Db = ? \
                 ) g ORDER BY 1, 2",
                [
                    db.to_owned(),
                    db.replace('_', "\\_"),
                    db.to_owned(),
                    db.to_owned(),
                    db.to_owned(),
                ],
            ),
        })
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
             UNION ALL SELECT 'routine', {}, {} FROM mysql.procs_priv WHERE User = ? AND Host = ? \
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
                    "SELECT '{kind}', CAST({name} AS CHAR), CAST(DEFINER AS CHAR) \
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
                    "SELECT '{kind}', CAST(CONCAT({schema}, '.', {name}) AS CHAR), \
                     CAST(DEFINER AS CHAR) FROM information_schema.{view} WHERE DEFINER = ?"
                )
            })
            .collect();
        CompiledStatement::with_text(
            format!("{} ORDER BY 1, 2", blocks.join(" UNION ALL ")),
            std::iter::repeat_n(definer_text(login), DEFINED.len()),
        )
    }

    /// MySQL objects have definers, not owners.
    fn foreign_owners_sql(&self, _logins: &[Login]) -> Option<CompiledStatement> {
        None
    }

    /// `DROP USER` drops its grants; it owns nothing.
    fn drop_owned_sql(&self, _login: &Login) -> Option<String> {
        None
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
