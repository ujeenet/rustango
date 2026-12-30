//! Tenant login errors; each says what to run or change.

use crate::sql::server::{InvalidName, LoginName};

use super::SecretError;

/// A right another login gave a tenant's login; only that one takes it back.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct KeptGrant {
    /// The database to connect to for `sql`.
    pub database: String,
    /// The login that gave the right.
    pub grantor: String,
    /// Ready to paste as a superuser: it acts as `grantor` and back.
    pub sql: String,
}

fn kept_grants(grants: &[KeptGrant]) -> String {
    let one = |g: &KeptGrant| format!("`{}` in database `{}`", g.sql, g.database);
    grants.iter().map(one).collect::<Vec<_>>().join(", ")
}

fn kept_login(login: &LoginName, off: bool, off_sql: &str, why: &LoginError) -> String {
    if off {
        format!("Until then `{login}` can no longer log in")
    } else if why.may_serve_others() {
        format!(
            "`{login}` can still log in, because something else may use it; if nothing does, run \
             `{off_sql};`"
        )
    } else {
        format!("Until then `{login}` can still log in with its old password: run `{off_sql};`")
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LoginError {
    /// No admin connection can manage this tenant's login.
    #[error(
        "tenant `{slug}` has no saved server to manage its login: add one with \
         `add-db-server`, then run `ensure-tenant-roles --tenant {slug}`"
    )]
    NoAdmin { slug: String },

    /// The admin login lacks rights the operation needs.
    #[error("{}", .0.refusal("the admin login"))]
    AdminLacks(Box<crate::tenancy::rights::RightsReport>),

    /// The step that hands `role`'s objects over was refused (raised by that
    /// step, not by SQLSTATE: Postgres reuses 42501).
    #[error(
        "the admin login cannot act for role `{role}` to hand over its objects: as a \
         superuser run `GRANT \"{role}\" TO <admin> WITH INHERIT TRUE, SET TRUE`, then run \
         the adopt again"
    )]
    CannotSetRole { role: LoginName },

    #[error(transparent)]
    Secret(#[from] SecretError),

    /// Database mode: the derived login is missing, on another password, or
    /// (MySQL) without rights on its database.
    #[error(
        "tenant `{slug}`'s login is not set up (missing, on another password, or without \
         rights on its database): run `ensure-tenant-roles --tenant {slug}`"
    )]
    NotEnsured { slug: String },

    /// The URL's derived login is not the one the tenant's database record names.
    #[error(
        "tenant `{slug}`'s URL logs in as `{login}`, but its database record names login \
         `{recorded}`: finish the move with `ensure-tenant-roles --adopt --tenant {slug}`, or \
         put the recorded login's URL back"
    )]
    RecordMismatch {
        slug: String,
        login: LoginName,
        recorded: String,
    },

    /// The URL logs in as another tenant's login.
    #[error(
        "tenant `{slug}`'s URL logs in as `{login}`, a login rustango derives for another \
         tenant: put this tenant's own URL back, or drop the user from it so its own login is used"
    )]
    ForeignLogin { slug: String, login: String },

    /// The URL names this tenant's login with a password not derived for it.
    #[error(
        "tenant `{slug}`'s URL logs in as its own login `{login}` with a password that is not \
         the derived one: drop the password from the URL"
    )]
    WrongPassword { slug: String, login: LoginName },

    /// The server refuses the login itself: a role missing under trust/peer
    /// auth, pg_hba, NOLOGIN, or the MySQL account host.
    #[error(
        "login `{login}` may not connect: either it is missing (run `ensure-tenant-roles`, \
         which makes it), or pg_hba.conf / NOLOGIN refuses it (let it through like the \
         registry login), or its MySQL account host does not match"
    )]
    LoginRefused { login: LoginName },

    /// The probe login failed for a reason other than its password.
    #[error("login `{login}` could not connect to prove its password: {}", .fault.advice())]
    ProbeFailed {
        login: LoginName,
        fault: crate::sql::connect_diagnosis::ConnectFault,
    },

    /// The server refused the derived password, as after a secret change.
    #[error(
        "login `{login}` refused its derived password: run `ensure-tenant-roles` after \
         changing {}, and keep the old value in {} until it has run",
        super::ROLE_SECRET_ENV,
        super::ROLE_SECRET_PREVIOUS_ENV
    )]
    SecretMismatch { login: LoginName },

    /// Grants beyond the plan.
    #[error(
        "login `{login}` holds rights beyond its plan ({}): revoke them with: {}",
        .extra.join(", "),
        .fix_sql.join("; ")
    )]
    ExtraRights {
        login: LoginName,
        extra: Vec<String>,
        fix_sql: Vec<String>,
    },

    /// Grants the plan needs and the login lacks.
    #[error(
        "login `{login}` lacks {}: run `ensure-tenant-roles`, or grant them with: {}",
        .missing.join(", "),
        .fix_sql.join("; ")
    )]
    MissingRights {
        login: LoginName,
        missing: Vec<String>,
        fix_sql: Vec<String>,
    },

    /// A secret reference cannot be rewritten in place.
    #[error(
        "tenant `{slug}`'s URL is a secret reference, which adopt cannot rewrite: point the \
         reference at a URL without user and password, then run the adopt again"
    )]
    UrlIsReference { slug: String },

    /// Rebuilding an object under its new definer failed part way.
    #[error(
        "could not rebuild `{object}` under the tenant's login; its original SQL is in the \
         run record: run the adopt again to finish or restore it"
    )]
    DefinerRebuild {
        object: String,
        original_sql: String,
    },

    /// Objects still name the login as definer; dropping it would orphan them.
    #[error(
        "login `{login}` still defines {}: rebuild them with `ensure-tenant-roles --adopt` \
         before the login is dropped",
        .objects.join(", ")
    )]
    DefinerRemains {
        login: LoginName,
        objects: Vec<String>,
    },

    /// MySQL 1419: binary logging is on and function creators are not trusted.
    #[error(
        "MySQL refuses triggers and functions from a login without SUPER while binary logging \
         is on: run `SET PERSIST log_bin_trust_function_creators = ON` (or set it in the \
         parameter group), then run the adopt again"
    )]
    UntrustedFunctionCreators,

    /// A negative `login_generation`.
    #[error(
        "tenant `{slug}` has login_generation {value}: set it back to the last value \
         `ensure-tenant-roles` stored (0 if it was never rotated)"
    )]
    BadGeneration { slug: String, value: i32 },

    /// `login_generation` is at its largest value.
    #[error(
        "tenant `{slug}`'s login_generation cannot go higher: set it back to 0 after \
         changing {}, then run `ensure-tenant-roles --rotate`",
        super::ROLE_SECRET_ENV
    )]
    GenerationExhausted { slug: String },

    /// Not a tenant URL a login can be read from.
    #[error("a tenant URL is not usable: {0}")]
    BadUrl(#[from] super::UrlProblem),

    /// A database or schema no tenant login may be derived for.
    #[error(transparent)]
    Name(#[from] InvalidName),

    /// Objects the login owns, which dropping it would drop too.
    #[error(
        "login `{login}` still owns {}: dropping it would drop them; give them another owner \
         (`REASSIGN OWNED BY` or `ALTER … OWNER TO`), or drop it with its data",
        .objects.join(", ")
    )]
    OwnsData {
        login: LoginName,
        objects: Vec<String>,
    },

    /// Rights other logins gave the login, which this admin may not revoke;
    /// Postgres keeps a role while any grant names it.
    #[error(
        "login `{login}` was not dropped: it holds rights that only the logins that gave them \
         can take back. As a superuser run {}; then run `DROP ROLE \"{login}\";`",
        kept_grants(.grants)
    )]
    #[non_exhaustive]
    GrantedByOthers {
        login: LoginName,
        grants: Vec<KeptGrant>,
    },

    /// A login nobody uses any more that could not be dropped. `off`: it
    /// can no longer log in; else `off_sql`, run as the admin, turns it off.
    /// One that owns a database or data is left on.
    #[error("{source}. {}", kept_login(.login, *.off, .off_sql, .source))]
    #[non_exhaustive]
    Kept {
        login: LoginName,
        off: bool,
        off_sql: String,
        source: Box<LoginError>,
    },

    /// Databases the login owns, which Postgres will not orphan.
    #[error(
        "login `{login}` owns database(s) {}: give them to the admin with `ALTER DATABASE … \
         OWNER TO <admin>`, then drop the login again",
        .databases.join(", ")
    )]
    OwnsDatabase {
        login: LoginName,
        databases: Vec<String>,
    },

    /// The tenant login owns its database, which the migrator may not take over.
    #[error(
        "tenant login `{login}` owns its database `{database}`, which the migrator cannot \
         take over: make the migrator own it (`ALTER DATABASE \"{database}\" OWNER TO \
         <migrator>` as a superuser) or run the fleet as a superuser"
    )]
    OwnsItsDatabase { login: LoginName, database: String },

    /// The migrator could not take over what the tenant login made.
    #[error(
        "tenant login `{login}` owns objects in its database, which the migrator must own \
         before it runs anything there: grant it the login's rights (`GRANT \"{login}\" TO \
         <migrator>`) or run `{}` as a superuser, then migrate again",
        .fix_sql.join("; ")
    )]
    MigratorCannotOwn {
        login: LoginName,
        fix_sql: Vec<String>,
    },

    /// Tenant SQL could create objects another login later runs.
    #[error(
        "{who} can create objects ({}), so tenant SQL could plant code another login runs: as \
         the owner run {}; then run `ensure-tenant-roles` again",
        .objects.join(", "),
        .fix_sql.join("; ")
    )]
    CanCreate {
        who: String,
        objects: Vec<String>,
        fix_sql: Vec<String>,
    },

    /// Grants a revoke left in place (another grantor's, or the owner's).
    #[error(
        "grants on `{target}` remain after the revoke ({}): revoke them as their grantor or \
         the owner, then run it again",
        .grants.join(", ")
    )]
    GrantsRemain { target: String, grants: Vec<String> },

    /// The admin's own login, or one the admin was told to keep.
    #[error("login `{login}` is the admin's own or protected: drop it by hand if you mean to")]
    Protected { login: LoginName },

    /// Only Postgres schema tenants are managed over the registry's pool.
    #[error(
        "only Postgres schema tenants manage their logins over the registry's pool: add a \
         saved server with `add-db-server` for this tenant"
    )]
    BorrowedAdmin,

    /// The tenant login could still write the migration ledger.
    #[error("{reason}")]
    LedgerWritable { reason: String },

    /// SQLite: each tenant is a file, with no login to manage.
    #[error(
        "SQLite tenants have no logins: each tenant is its own file, so set its file \
         permissions instead"
    )]
    FileOnly,

    /// Another process holds this login's lock past the wait.
    #[error(
        "another process is setting up login `{login}`: run `ensure-tenant-roles` again \
         once it has finished"
    )]
    LockBusy { login: LoginName },

    /// Two tenants on one database would share one derived login.
    #[error(
        "tenants `{slug}` and `{other}` use the same database, so they would share one login: \
         give `{slug}` a database of its own, then run `ensure-tenant-roles` again"
    )]
    ScopeShared { slug: String, other: String },

    /// The tenant has siblings, whose grants adopt does not plan yet.
    #[error(
        "tenant `{slug}` has sibling databases, which its own login would not reach yet: \
         keep its current login, or drop the siblings from the schema-alias rule first"
    )]
    HasSiblings { slug: String },

    /// `--discard-old` or `--rotate-generation` while pods may still log in
    /// with the old password.
    #[error(
        "{} is still set, so pods may log in with the old password: unset it, roll every \
         pod, then run this command again",
        super::ROLE_SECRET_PREVIOUS_ENV
    )]
    PreviousSecretSet,

    /// A per-tenant rotation of a tenant that has no derived login.
    #[error(
        "tenant `{slug}` does not log in as its own derived login: run \
         `ensure-tenant-roles --adopt --tenant {slug}` first"
    )]
    NotDerived { slug: String },

    /// Adopt of a tenant already on its derived login.
    #[error(
        "tenant `{slug}` already logs in as its own login: run `ensure-tenant-roles --check \
         --tenant {slug}` to see its state"
    )]
    AlreadyDerived { slug: String },

    /// The URL comes from `url_template`, which adopt cannot rewrite.
    #[error(
        "tenant `{slug}`'s URL comes from url_template: drop the user and password from the \
         template so every tenant logs in as its own login, then run `ensure-tenant-roles`"
    )]
    FromTemplate { slug: String },

    /// A step the server refused. Carries the driver's code only: login
    /// statements hold passwords.
    #[error(
        "could not {step} for a tenant login{}: grant the admin login what \
         `ensure-tenant-roles --check` lists, then run it again",
        .code.as_deref().map(|c| format!(" (server code {c})")).unwrap_or_default()
    )]
    Step {
        step: LoginStep,
        code: Option<String>,
    },
}

/// The login step a [`LoginError::Step`] failed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoginStep {
    Connect,
    Lock,
    CreateLogin,
    SetPassword,
    LoginOptions,
    Grant,
    Revoke,
    ReadCatalog,
    DropOwned,
    DropLogin,
    /// Refuse new sessions of a login that has to stay.
    DisableLogin,
    DiscardOldPassword,
    Harden,
    /// Hand a login's objects to another.
    Reown,
}

impl std::fmt::Display for LoginStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Connect => "connect",
            Self::Lock => "take the login lock",
            Self::CreateLogin => "create the login",
            Self::SetPassword => "set the password",
            Self::LoginOptions => "set the login options",
            Self::Grant => "grant the plan",
            Self::Revoke => "revoke grants",
            Self::ReadCatalog => "read the grant catalogs",
            Self::DropOwned => "drop what the login owns",
            Self::DropLogin => "drop the login",
            Self::DisableLogin => "turn the login off",
            Self::DiscardOldPassword => "discard the old password",
            Self::Harden => "lock the login down",
            Self::Reown => "hand the objects to the tenant login",
        })
    }
}

impl LoginError {
    /// The login owns something that is not this tenant's storage, so an app
    /// may still log in as it.
    pub(crate) fn may_serve_others(&self) -> bool {
        matches!(self, Self::OwnsDatabase { .. } | Self::OwnsData { .. })
    }

    /// `e` at `step`, keeping only the driver's code.
    pub(crate) fn at(step: LoginStep, e: &crate::sql::ExecError) -> Self {
        Self::Step {
            step,
            code: driver_code(e),
        }
    }
}

/// The SQLSTATE (MySQL: the error number) of a driver error.
fn driver_code(e: &crate::sql::ExecError) -> Option<String> {
    let crate::sql::ExecError::Driver(crate::sql::sqlx::Error::Database(db)) = e else {
        return None;
    };
    #[cfg(feature = "mysql")]
    if let Some(my) = db.try_downcast_ref::<crate::sql::sqlx::mysql::MySqlDatabaseError>() {
        return Some(my.number().to_string());
    }
    db.code().map(std::borrow::Cow::into_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A kept login that owns something is left on, and the text says why.
    #[test]
    fn a_kept_owner_is_said_to_be_on_for_others() {
        let login = LoginName::new("rgo_t_x").unwrap();
        for source in [
            LoginError::OwnsData {
                login: login.clone(),
                objects: vec!["relation acme.t".into()],
            },
            LoginError::OwnsDatabase {
                login: login.clone(),
                databases: vec!["other".into()],
            },
        ] {
            assert!(source.may_serve_others());
            let kept = LoginError::Kept {
                login: login.clone(),
                off: false,
                off_sql: "ALTER ROLE x NOLOGIN".into(),
                source: Box::new(source),
            };
            let text = kept.to_string();
            assert!(text.contains("something else may use it"), "{text}");
            assert!(text.contains("ALTER ROLE x NOLOGIN"), "{text}");
        }
    }

    #[test]
    fn every_refusal_names_its_fix() {
        let login = LoginName::new("rgo_t_x").unwrap();
        let cases = [
            LoginError::NoAdmin { slug: "a".into() },
            LoginError::CannotSetRole {
                role: login.clone(),
            },
            LoginError::Secret(SecretError::Missing),
            LoginError::NotEnsured { slug: "a".into() },
            LoginError::RecordMismatch {
                slug: "a".into(),
                login: login.clone(),
                recorded: "acme".into(),
            },
            LoginError::ForeignLogin {
                slug: "a".into(),
                login: "rgo_t_y".into(),
            },
            LoginError::WrongPassword {
                slug: "a".into(),
                login: login.clone(),
            },
            LoginError::LoginRefused {
                login: login.clone(),
            },
            LoginError::SecretMismatch {
                login: login.clone(),
            },
            LoginError::ExtraRights {
                login: login.clone(),
                extra: vec!["CREATE".into()],
                fix_sql: vec!["REVOKE …".into()],
            },
            LoginError::MissingRights {
                login: login.clone(),
                missing: vec!["SELECT".into()],
                fix_sql: vec!["GRANT …".into()],
            },
            LoginError::UrlIsReference { slug: "a".into() },
            LoginError::DefinerRebuild {
                object: "v".into(),
                original_sql: "CREATE VIEW secret_body".into(),
            },
            LoginError::DefinerRemains {
                login: login.clone(),
                objects: vec!["v".into()],
            },
            LoginError::UntrustedFunctionCreators,
            LoginError::BadGeneration {
                slug: "a".into(),
                value: -1,
            },
            LoginError::GenerationExhausted { slug: "a".into() },
            LoginError::BadUrl(super::super::UrlProblem::Ambiguous),
            LoginError::BadUrl(super::super::UrlProblem::NotAServer),
            LoginError::BadUrl(super::super::UrlProblem::NoHost),
            LoginError::BadUrl(super::super::UrlProblem::RoutingKey { key: "user".into() }),
            LoginError::OwnsData {
                login: LoginName::new("rgo_t_x").unwrap(),
                objects: vec!["relation acme.t".into()],
            },
            LoginError::GrantedByOthers {
                login: login.clone(),
                grants: vec![KeptGrant {
                    database: "app".into(),
                    grantor: "other".into(),
                    sql: "REVOKE …".into(),
                }],
            },
            LoginError::Kept {
                login: login.clone(),
                off: false,
                off_sql: "ALTER ROLE …".into(),
                source: Box::new(LoginError::NoAdmin { slug: "a".into() }),
            },
            LoginError::OwnsDatabase {
                login: LoginName::new("rgo_t_x").unwrap(),
                databases: vec!["acme".into()],
            },
            LoginError::OwnsItsDatabase {
                login: LoginName::new("app").unwrap(),
                database: "acme".into(),
            },
            LoginError::MigratorCannotOwn {
                login: LoginName::new("app").unwrap(),
                fix_sql: vec!["ALTER TABLE …".into()],
            },
            LoginError::CanCreate {
                who: "PUBLIC".into(),
                objects: vec!["CREATE on schema public".into()],
                fix_sql: vec!["REVOKE …".into()],
            },
            LoginError::GrantsRemain {
                target: "acme".into(),
                grants: vec!["u: SELECT".into()],
            },
            LoginError::Protected {
                login: LoginName::new("rgo_t_x").unwrap(),
            },
            LoginError::BorrowedAdmin,
            LoginError::ProbeFailed {
                login: LoginName::new("rgo_t_x").unwrap(),
                fault: crate::sql::connect_diagnosis::ConnectFault::Unreachable,
            },
            LoginError::FileOnly,
            LoginError::ScopeShared {
                slug: "a".into(),
                other: "b".into(),
            },
            LoginError::HasSiblings { slug: "a".into() },
            LoginError::PreviousSecretSet,
            LoginError::NotDerived { slug: "a".into() },
            LoginError::AlreadyDerived { slug: "a".into() },
            LoginError::FromTemplate { slug: "a".into() },
            LoginError::LockBusy {
                login: LoginName::new("rgo_t_x").unwrap(),
            },
            LoginError::Step {
                step: LoginStep::SetPassword,
                code: Some("1045".into()),
            },
        ];
        let verbs = [
            "run", "add", "put", "drop", "let", "revoke", "grant", "set", "percent", "rebuild",
            "generate", "point", "resolve", "put", "drop",
        ];
        for e in cases {
            let text = e.to_string().to_lowercase();
            assert!(verbs.iter().any(|v| text.contains(v)), "no fix in: {text}");
            assert!(!text.contains("secret_body"), "{text}");
        }
    }
}

#[cfg(test)]
mod step_tests {
    use super::*;

    /// Login statements hold passwords: a failed one keeps only its code.
    #[test]
    fn a_failed_step_never_shows_the_driver_text() {
        let e = crate::sql::ExecError::Driver(crate::sql::sqlx::Error::Protocol(
            "near IDENTIFIED BY 's3cret-pass'".into(),
        ));
        let text = LoginError::at(LoginStep::SetPassword, &e).to_string();
        assert!(!text.contains("s3cret"), "{text}");
        assert!(text.contains("set the password"), "{text}");
    }
}

#[cfg(all(test, feature = "postgres"))]
mod login_failure_tests {
    use super::*;
    use crate::sql::sqlx;
    use crate::tenancy::TenancyError;

    fn role(secret: u8, database: &str) -> super::super::TenantLogin {
        use crate::auth::signed_cookie::SessionSecret;
        use crate::tenancy::logins::{LoginDeriver, LoginGeneration, LoginScope};
        LoginDeriver::new(SessionSecret::from_bytes(vec![secret; 32]), None).login_for(
            &LoginScope::schema(database, "acme").unwrap(),
            LoginGeneration::ZERO,
        )
    }

    #[derive(Debug)]
    struct Refused(&'static str);
    impl std::fmt::Display for Refused {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("refused")
        }
    }
    impl std::error::Error for Refused {}
    impl sqlx::error::DatabaseError for Refused {
        fn message(&self) -> &str {
            "refused"
        }
        fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
            Some(self.0.into())
        }
        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }
        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }
    }

    /// Only a wrong password is one a new password fixes; `pg_hba.conf` is not.
    #[test]
    fn only_28p01_is_a_bad_password() {
        let err = |code| sqlx::Error::Database(Box::new(Refused(code)));
        assert!(super::super::wrong_password(&err("28P01")));
        assert!(!super::super::wrong_password(&err("28000")));
        assert!(matches!(
            crate::tenancy::pools::role_refused(&role(7, "app"), err("28000")),
            TenancyError::Login(LoginError::LoginRefused { .. })
        ));
        assert!(matches!(
            crate::tenancy::pools::role_refused(&role(7, "app"), err("28P01")),
            TenancyError::Login(LoginError::SecretMismatch { .. })
        ));
    }
}
