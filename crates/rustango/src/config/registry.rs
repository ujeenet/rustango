//! Every settings key, who reads it, and which env vars win over it.
//!
//! A test walks the [`Settings`](super::Settings) type and fails when a field has no row
//! here, so a new key needs a row. The reader a row names is not verified.

use crate::server::shutdown::options;

/// Who reads a key. There is no "nothing": such a key is removed and
/// listed in [`REMOVED`], which the loader refuses.
#[derive(Clone, Copy)]
pub(crate) enum Reader {
    /// The framework applies it.
    Framework,
    /// Only the named constructor reads it, and the app calls that.
    App(&'static str),
    /// Only a tenancy app (`Cli::tenancy()`) reads it.
    Tenancy,
    /// A tenancy app reads it, and the named constructor the app calls.
    TenancyOrApp(&'static str),
}

/// One settings key.
pub(crate) struct Key {
    /// `section.key`, as in `[section] key`.
    pub(crate) path: &'static str,
    pub(crate) reader: Reader,
    /// Its value is never printed.
    pub(crate) secret: bool,
    /// Bare env vars that win over the file and `RUSTANGO__*`.
    pub(crate) env: &'static [&'static str],
}

const fn key(path: &'static str, reader: Reader) -> Key {
    Key {
        path,
        reader,
        secret: false,
        env: &[],
    }
}

/// A key whose bare variables win over the file.
const fn env_key(path: &'static str, reader: Reader, env: &'static [&'static str]) -> Key {
    Key {
        path,
        reader,
        secret: false,
        env,
    }
}

const fn secret(path: &'static str, reader: Reader) -> Key {
    Key {
        path,
        reader,
        secret: true,
        env: &[],
    }
}

const F: Reader = Reader::Framework;
const TENANCY: Reader = Reader::Tenancy;
const ADMIN: Reader = Reader::App("admin::Builder::from_settings");
const ANY_ADMIN: Reader = Reader::TenancyOrApp("admin::Builder::from_settings");
const JOBS: Reader = Reader::App("jobs::inmemory_from_settings");
const MAIL_ADMINS: Reader = Reader::App("email::mail_admins and mail_managers");
const JWT: Reader = Reader::App("auth_routes::Config::with_jwt_settings");
const I18N: Reader = Reader::App("i18n::Translator::from_settings");
const MCP: Reader = Reader::App("mcp::secure_tenant_router_from_settings");
const STORAGE: Reader = Reader::App("storage::StorageRegistry::from_settings");

/// Keys that did nothing and were removed in 0.62.0, with what to use
/// instead. A settings file or `RUSTANGO__*` var that sets one fails to load.
pub(crate) const REMOVED: &[(&str, &str)] = &[
    (
        "sso",
        "add an SSO provider in the admin (per tenant in a tenancy app)",
    ),
    ("admin.primary_color", "use [brand] primary_color"),
    ("admin.csrf_cookie_secure", "use [security] secure_cookies"),
];

/// `[routes]` keys only a tenancy app reads: set on a single-database app,
/// they change nothing.
#[cfg(feature = "manage")]
pub(crate) fn tenancy_only_routes(s: &super::RoutesSettings) -> Vec<&'static str> {
    [
        ("routes.legacy_preset", s.legacy_preset.is_some()),
        ("routes.login_url", s.login_url.is_some()),
        ("routes.logout_url", s.logout_url.is_some()),
        ("routes.brand_url", s.brand_url.is_some()),
        ("routes.account_totp_url", s.account_totp_url.is_some()),
        (
            "routes.impersonation_handoff_url",
            s.impersonation_handoff_url.is_some(),
        ),
    ]
    .into_iter()
    .filter(|(_, set)| *set)
    .map(|(k, _)| k)
    .filter(|k| {
        KEYS.iter()
            .any(|key| key.path == *k && matches!(key.reader, Reader::Tenancy))
    })
    .collect()
}

/// The [`REMOVED`] entry an ignored key path falls under.
pub(crate) fn removed(path: &str) -> Option<(&'static str, &'static str)> {
    REMOVED.iter().copied().find(|(k, _)| {
        path == *k
            || path
                .strip_prefix(k)
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

/// The keys that name the database piece by piece. An address in the
/// environment replaces them all.
#[cfg(feature = "manage")]
pub(crate) const DATABASE_PARTS: &[&str] = &[
    "database.driver",
    "database.host",
    "database.port",
    "database.user",
    "database.password",
    "database.password_file",
    "database.name",
    "database.params",
];

/// Every key of [`Settings`](super::Settings), in section order.
pub(crate) const KEYS: &[Key] = &[
    Key {
        path: "database.url",
        reader: F,
        secret: true,
        env: crate::env::DATABASE_ENV_VARS,
    },
    // No bare env var here: `DB_*` replaces the whole address, never one key.
    key("database.driver", F),
    key("database.host", F),
    key("database.port", F),
    key("database.user", F),
    secret("database.password", F),
    secret("database.password_file", F),
    key("database.name", F),
    // Can hold `password=`.
    secret("database.params", F),
    key("database.backend", F),
    key("database.pool_max_size", F),
    key("database.pool_min_size", F),
    key("database.pool_acquire_timeout_secs", F),
    key("database.pool_idle_timeout_secs", F),
    key("database.pool_max_lifetime_secs", F),
    key("database.pool_test_before_acquire", F),
    key("database.pool_idle_ping_secs", F),
    key("database.sqlite_synchronous", F),
    key("database.sqlite_memory_stats", F),
    key("database.sqlite_checkpoint_ms", F),
    key("admin.allowed_tables", ANY_ADMIN),
    key("admin.read_only_tables", ANY_ADMIN),
    key("admin.title", ANY_ADMIN),
    key("admin.subtitle", ANY_ADMIN),
    key("admin.logo_url", ADMIN),
    key("admin.theme_mode", ADMIN),
    key("admin.url_prefix", ANY_ADMIN),
    key("admin.require_access_admin", TENANCY),
    key("admin.session_timeout_minutes", ANY_ADMIN),
    key("admin.docs_link", ANY_ADMIN),
    env_key("tenancy.apex_domain", F, &["RUSTANGO_APEX_DOMAIN"]),
    key("tenancy.schema_aliases", F),
    key("tenancy.provision", F),
    env_key(
        "tenancy.sso_central_host",
        F,
        &["RUSTANGO_SSO_CENTRAL_HOST"],
    ),
    key("tenancy.max_cached_database_pools", TENANCY),
    key("tenancy.database_pool_max_connections", TENANCY),
    key("tenancy.max_cached_scoped_pools", TENANCY),
    key("tenancy.scoped_pool_max_connections", TENANCY),
    key("cache.backend", F),
    secret("cache.redis_url", F),
    key("cache.file_cache_dir", F),
    key("cache.file_cache_max_entries", F),
    key("cache.file_cache_max_bytes", F),
    key("cache.redis_connect_timeout_ms", F),
    key("cache.redis_command_timeout_ms", F),
    key("jobs.backend", JOBS),
    key("jobs.concurrency", JOBS),
    env_key("workers.probe_addr", F, &["RUSTANGO_PROBE_ADDR"]),
    key("mail.backend", F),
    key("mail.smtp_host", F),
    key("mail.smtp_port", F),
    key("mail.smtp_username", F),
    secret("mail.smtp_password", F),
    key("mail.smtp_tls", F),
    key("mail.smtp_timeout_secs", F),
    key("mail.from_address", F),
    key("mail.server_email", MAIL_ADMINS),
    key("mail.email_subject_prefix", MAIL_ADMINS),
    key("mail.admins", MAIL_ADMINS),
    key("mail.managers", MAIL_ADMINS),
    key("mail.allow_recipients", F),
    key("mail.file_email_dir", F),
    env_key("server.bind", F, &["RUSTANGO_BIND"]),
    key("server.request_timeout_secs", F),
    key("server.max_body_bytes", F),
    key("server.compression_level", F),
    key("server.shutdown_timeout_secs", F),
    key("server.migrate_on_boot", F),
    key("server.migrate_lock_timeout_secs", F),
    key("server.trusted_proxies", F),
    env_key("server.runtime", F, &[options::RUNTIME_ENV]),
    env_key("server.max_connections", F, &[options::MAX_CONNECTIONS_ENV]),
    env_key(
        "server.header_read_timeout_secs",
        F,
        &[options::HEADER_READ_TIMEOUT_ENV],
    ),
    env_key(
        "server.keep_alive_timeout_secs",
        F,
        &[options::KEEP_ALIVE_TIMEOUT_ENV],
    ),
    key("server.routes", F),
    key("auth.jwt.access_ttl_secs", JWT),
    key("auth.jwt.refresh_ttl_secs", JWT),
    key("auth.jwt.issuer", JWT),
    key("auth.jwt.audience", JWT),
    key("auth.argon2_memory_kib", F),
    key("auth.argon2_iterations", F),
    key("auth.argon2_parallelism", F),
    key("auth.lockout_threshold", F),
    key("auth.lockout_duration_secs", F),
    key("auth.login_ip_limit", F),
    key("auth.login_ip_window_secs", F),
    key("auth.login_global_limit", F),
    key("auth.login_global_window_secs", F),
    key("auth.hash_wait_ms", F),
    key("auth.login_field", F),
    key("brand.name", F),
    key("brand.tagline", F),
    key("brand.logo_url", F),
    key("brand.logo_path", F),
    key("brand.primary_color", F),
    key("brand.theme_mode", F),
    key("theme.css", F),
    key("security.headers_preset", F),
    key("security.csp", F),
    key("security.hsts_max_age_secs", F),
    key("security.cors_allowed_origins", F),
    key("security.cors_allowed_headers", F),
    key("security.cors_expose_headers", F),
    key("security.cors_allow_credentials", F),
    key("security.allowed_hosts", F),
    key("security.csrf_trusted_origins", F),
    key("security.secure_ssl_redirect", F),
    key("security.secure_redirect_exempt", F),
    key("security.secure_proxy_ssl_header", F),
    key("security.secure_cookies", F),
    key("routes.legacy_preset", TENANCY),
    key("routes.login_url", TENANCY),
    key("routes.logout_url", TENANCY),
    key("routes.admin_url", F),
    key("routes.audit_url", F),
    key("routes.static_url", F),
    key("routes.brand_url", TENANCY),
    key("routes.change_password_url", F),
    key("routes.account_totp_url", TENANCY),
    key("routes.impersonation_handoff_url", TENANCY),
    key("audit.retention_days", F),
    key("audit.redact_query_params", F),
    key("audit.redact_paths", F),
    env_key("logging.level", F, &["RUST_LOG"]),
    key("logging.format", F),
    key("logging.color", F),
    key("logging.with_thread_ids", F),
    key("logging.with_line_numbers", F),
    key("logging.without_targets", F),
    key("logging.file_dir", F),
    key("logging.file_prefix", F),
    key("logging.file_rotation", F),
    key("logging.file_only", F),
    key("logging.access_log", F),
    key("i18n.default_locale", I18N),
    key("i18n.languages", I18N),
    key("i18n.locale_paths", I18N),
    key("i18n.fallback_chain", I18N),
    key("mcp.prefix", MCP),
    key("mcp.token_ttl_secs", MCP),
    key("mcp.enable_sse", MCP),
    key("mcp.allowed_origins", MCP),
    key("mcp.rate_limit_per_minute", MCP),
    key("mcp.max_tools_listed", MCP),
    key("mcp.max_body_bytes", MCP),
    key("storage.default", STORAGE),
    // Disk entries hold account keys.
    secret("storage.disks", STORAGE),
    key("migrate.engine", F),
    key("migrate.boot", F),
    key("migrate.boot_stale_after_secs", F),
    key("migrate.fleet_parallel", F),
    key("migrate.fleet_canaries", F),
    key("migrate.fleet_max_failures", F),
    key("migrate.fleet_active_only", F),
    key("migrate.table_lock_timeout_secs", F),
    secret("migrate.database_url", F),
    key("errors.enabled", F),
    key("errors.templates", F),
    key("errors.htmx_target", F),
    key("errors.format", F),
];

/// The row for `path`, or for the map it sits in (`storage.disks.x.y`).
pub(crate) fn find(path: &str) -> Option<&'static Key> {
    KEYS.iter().find(|k| {
        path == k.path
            || path
                .strip_prefix(k.path)
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;
    use serde::de::{self, Deserialize, IntoDeserializer, Visitor};
    use std::cell::RefCell;
    use std::iter;

    /// A deserializer that walks [`Settings`]' own shape: it records each
    /// leaf path, and sets only `target` (every other `Option` is `None`).
    struct Probe<'a> {
        path: String,
        target: Option<&'a str>,
        seen: &'a RefCell<Vec<String>>,
    }

    type E = de::value::Error;

    impl Probe<'_> {
        fn leaf(&self) {
            self.seen.borrow_mut().push(self.path.clone());
        }
    }

    macro_rules! leaf {
        ($($name:ident => $visit:ident($($v:expr)?)),* $(,)?) => {$(
            fn $name<V: Visitor<'de>>(self, v: V) -> Result<V::Value, E> {
                self.leaf();
                v.$visit($($v)?)
            }
        )*};
    }

    impl<'de> de::Deserializer<'de> for Probe<'_> {
        type Error = E;

        leaf! {
            deserialize_any => visit_unit(),
            deserialize_bool => visit_bool(true),
            deserialize_i8 => visit_i64(1),
            deserialize_i16 => visit_i64(1),
            deserialize_i32 => visit_i64(1),
            deserialize_i64 => visit_i64(1),
            deserialize_u8 => visit_u64(1),
            deserialize_u16 => visit_u64(1),
            deserialize_u32 => visit_u64(1),
            deserialize_u64 => visit_u64(1),
            deserialize_f32 => visit_f64(1.0),
            deserialize_f64 => visit_f64(1.0),
            deserialize_char => visit_char('x'),
            deserialize_str => visit_str("x"),
            deserialize_string => visit_str("x"),
            deserialize_bytes => visit_bytes(b"x"),
            deserialize_byte_buf => visit_bytes(b"x"),
            deserialize_unit => visit_unit(),
            deserialize_identifier => visit_str("x"),
            deserialize_ignored_any => visit_unit(),
        }

        fn deserialize_option<V: Visitor<'de>>(self, v: V) -> Result<V::Value, E> {
            self.leaf();
            if self.target == Some(self.path.as_str()) {
                v.visit_some(self)
            } else {
                v.visit_none()
            }
        }

        fn deserialize_seq<V: Visitor<'de>>(self, v: V) -> Result<V::Value, E> {
            self.leaf();
            v.visit_seq(de::value::SeqDeserializer::<_, E>::new(iter::empty::<()>()))
        }

        fn deserialize_map<V: Visitor<'de>>(self, v: V) -> Result<V::Value, E> {
            self.leaf();
            v.visit_map(de::value::MapDeserializer::<_, E>::new(iter::empty::<(
                (),
                (),
            )>()))
        }

        fn deserialize_enum<V: Visitor<'de>>(
            self,
            _: &'static str,
            variants: &'static [&'static str],
            v: V,
        ) -> Result<V::Value, E> {
            self.leaf();
            v.visit_enum(variants[0].into_deserializer())
        }

        fn deserialize_struct<V: Visitor<'de>>(
            self,
            _: &'static str,
            fields: &'static [&'static str],
            v: V,
        ) -> Result<V::Value, E> {
            v.visit_map(Fields {
                probe: self,
                fields,
                next: 0,
            })
        }

        fn deserialize_newtype_struct<V: Visitor<'de>>(
            self,
            _: &'static str,
            v: V,
        ) -> Result<V::Value, E> {
            v.visit_newtype_struct(self)
        }

        serde::forward_to_deserialize_any! {
            i128 u128 unit_struct tuple tuple_struct
        }
    }

    struct Fields<'a> {
        probe: Probe<'a>,
        fields: &'static [&'static str],
        next: usize,
    }

    impl<'de> de::MapAccess<'de> for Fields<'_> {
        type Error = E;

        fn next_key_seed<K: de::DeserializeSeed<'de>>(
            &mut self,
            seed: K,
        ) -> Result<Option<K::Value>, E> {
            let Some(name) = self.fields.get(self.next) else {
                return Ok(None);
            };
            seed.deserialize((*name).into_deserializer()).map(Some)
        }

        fn next_value_seed<V: de::DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, E> {
            let name = self.fields[self.next];
            self.next += 1;
            let path = if self.probe.path.is_empty() {
                name.to_owned()
            } else {
                format!("{}.{name}", self.probe.path)
            };
            seed.deserialize(Probe {
                path,
                target: self.probe.target,
                seen: self.probe.seen,
            })
        }
    }

    fn probe(target: Option<&str>) -> (Settings, Vec<String>) {
        let seen = RefCell::new(Vec::new());
        let s = Settings::deserialize(Probe {
            path: String::new(),
            target,
            seen: &seen,
        })
        .expect("Settings deserializes from the probe");
        let mut paths = seen.into_inner();
        paths.dedup();
        (s, paths)
    }

    /// A new settings field must name its reader here.
    #[test]
    fn every_settings_field_has_a_registry_row() {
        let (_, fields) = probe(None);
        let rows: Vec<&str> = KEYS.iter().map(|k| k.path).collect();
        let missing: Vec<&String> = fields
            .iter()
            .filter(|f| !rows.contains(&f.as_str()))
            .collect();
        let stale: Vec<&&str> = rows
            .iter()
            .filter(|r| !fields.iter().any(|f| f == *r))
            .collect();
        assert!(
            missing.is_empty(),
            "settings fields with no row in config/registry.rs KEYS: {missing:?}"
        );
        assert!(stale.is_empty(), "registry rows with no field: {stale:?}");
        assert_eq!(rows.len(), fields.len(), "duplicate registry rows");
    }

    /// The start warning names each page address a single-database app ignores.
    #[cfg(feature = "manage")]
    #[test]
    fn the_two_factor_page_is_a_tenancy_route() {
        let mut routes = crate::config::RoutesSettings::default();
        routes.account_totp_url = Some("/me/two-factor".into());
        assert_eq!(tenancy_only_routes(&routes), ["routes.account_totp_url"]);
    }

    #[test]
    fn find_maps_a_disk_key_to_its_map() {
        assert_eq!(
            find("storage.disks.uploads.account_key").map(|k| k.path),
            Some("storage.disks")
        );
        assert_eq!(find("database.url").map(|k| k.path), Some("database.url"));
        assert!(find("database.urls").is_none());
    }
}
