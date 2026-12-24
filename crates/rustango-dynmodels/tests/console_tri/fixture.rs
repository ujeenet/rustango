//! What the console suites share: the model that holds the specs, runtime
//! tables built from code, and a browser's view of one admin.

#![allow(dead_code)]

use std::sync::OnceLock;

use axum::body::{to_bytes, Body};
use axum::http::{header, Request};
use axum::Router;
use rustango::core::{FieldSchema, FieldType, ModelSchema};
use rustango::sql::{Auto, Pool};
use rustango::Model;
use rustango_dynmodels::{
    Console, DynColumn, DynIdent, DynModel, DynModelSpec, DynSpecSource, DynSpecs, DynType,
    ReflectOptions,
};
use tower::ServiceExt as _;

/// The app's table of tables.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "radm_table_spec",
    display = "name",
    verbose_name_plural = "Tables"
)]
pub struct TableSpec {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 63, unique)]
    pub name: String,
    #[rustango(max_length = 63)]
    pub label: String,
    pub spec: serde_json::Value,
    pub version: i64,
}

impl DynSpecSource for TableSpec {
    const LABEL_FIELD: Option<&'static str> = Some("label");
}

impl TableSpec {
    pub fn of(shape: &ModelSchema, label: &str) -> Self {
        Self {
            id: Auto::default(),
            name: shape.table.to_owned(),
            label: label.to_owned(),
            spec: spec_of(shape),
            version: 1,
        }
    }
}

/// The console of this process, installed once.
pub fn console() -> &'static Console {
    static CONSOLE: OnceLock<Console> = OnceLock::new();
    CONSOLE.get_or_init(|| {
        let console = Console::new(DynSpecs::new::<TableSpec>("ud_").unwrap());
        console.clone().install().expect("the first one");
        console
    })
}

pub fn key() -> FieldSchema {
    let mut id = column("id", FieldType::I64, None);
    id.primary_key = true;
    id.auto = true;
    id
}

pub fn column(name: &'static str, ty: FieldType, max: Option<u32>) -> FieldSchema {
    let mut f = FieldSchema::new(name, name, ty);
    f.max_length = max;
    f
}

/// A table as the migration emitter makes it; no model registers it.
pub fn table(name: &'static str, fields: Vec<FieldSchema>) -> &'static ModelSchema {
    let mut schema = ModelSchema::new(name, name);
    schema.fields = Box::leak(fields.into_boxed_slice());
    Box::leak(Box::new(schema))
}

/// `shape` as its owner writes it; `shelf_mark` is a secret only the spec tells.
pub fn spec_of(shape: &ModelSchema) -> serde_json::Value {
    let columns = shape.fields.iter().map(|f| {
        let ty = match f.ty {
            FieldType::I64 => DynType::I64,
            FieldType::I32 => DynType::I32,
            FieldType::String => DynType::String,
            other => panic!("add {other:?} to the fixture"),
        };
        let mut c = DynColumn::new(DynIdent::column(f.column).unwrap(), ty);
        c.nullable = f.nullable;
        c.primary_key = f.primary_key;
        c.max_length = f.max_length;
        c.secret = f.column == "shelf_mark";
        c
    });
    let name = DynIdent::new(shape.table.to_owned()).unwrap();
    serde_json::to_value(DynModelSpec::new(name, columns.collect())).unwrap()
}

/// `table` as its database has it, every column readable and writable.
pub async fn live(pool: &Pool, table: &str) -> DynModel {
    let table = DynIdent::new(table.to_owned()).unwrap();
    let mut opts = ReflectOptions::default();
    // An option may name only a column the table has.
    let all = DynModel::reflect(&table, pool).await.unwrap();
    if all.columns().any(|c| c.name == "api_key") {
        opts = opts.not_secret(&["api_key"]);
    }
    DynModel::reflect_with(&table, opts, pool).await.unwrap()
}

/// One admin as one user sees it.
pub struct Site {
    app: Router,
    org: String,
    cookie: String,
}

pub struct Page {
    pub status: u16,
    pub body: String,
    location: String,
    /// `name=value` of a session cookie it set.
    session: String,
}

impl Page {
    /// The write went through: a redirect, not to a login page.
    pub fn saved(self) {
        assert_eq!(self.status, 303, "{}", self.body);
        assert!(!self.location.contains("login"), "{}", self.location);
    }
}

impl Site {
    pub fn new(app: Router, org: &str, cookie: String) -> Self {
        Self {
            app,
            org: org.to_owned(),
            cookie,
        }
    }

    /// `app` after its login form took `form`.
    pub async fn sign_in(app: Router, uri: &str, form: &str) -> Self {
        let mut site = Self::new(app, "", String::new());
        site.cookie = site.post(uri, form).await.session;
        assert!(site.cookie.contains("session="), "not signed in");
        site
    }

    async fn send(&self, method: &str, uri: &str, body: &str) -> Page {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-org", &self.org)
            .header(header::COOKIE, format!("rustango_csrf=t; {}", self.cookie))
            .header("x-csrf-token", "t")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body.to_owned()))
            .unwrap();
        let r = self.app.clone().oneshot(req).await.unwrap();
        let location = r.headers().get(header::LOCATION);
        let location = location.map_or("", |l| l.to_str().unwrap()).to_owned();
        let set = r.headers().get_all(header::SET_COOKIE).iter();
        let set = set.filter_map(|c| c.to_str().ok()?.split(';').next());
        let session = set.filter(|c| c.contains("session=")).last();
        let session = session.unwrap_or_default().to_owned();
        let status = r.status().as_u16();
        let body = to_bytes(r.into_body(), 4 << 20).await.unwrap();
        Page {
            status,
            body: String::from_utf8_lossy(&body).into_owned(),
            location,
            session,
        }
    }

    pub async fn get(&self, uri: &str) -> Page {
        self.send("GET", uri, "").await
    }

    /// The page at `uri`, which must be there.
    pub async fn ok(&self, uri: &str) -> String {
        let page = self.get(uri).await;
        assert_eq!(page.status, 200, "{uri}: {}", page.body);
        page.body
    }

    pub async fn post(&self, uri: &str, form: &str) -> Page {
        self.send("POST", uri, form).await
    }
}

#[cfg(feature = "tenancy")]
mod tenants {
    use std::sync::Arc;

    use rustango::auth::User;
    use rustango::sql::Pool;
    use rustango::tenancy::admin::TenantAdminBuilder;
    use rustango::tenancy::session::SessionSecret;
    use rustango::tenancy::{tenant_console, HeaderResolver, TenantDb};
    use rustango::testkit::client::TestClient;
    use rustango::testkit::two_tenants::{Side, TwoTenants};

    use super::Site;

    fn builder<DB: TenantDb>(tt: &TwoTenants<DB>) -> TenantAdminBuilder<DB> {
        let pools = Arc::clone(tt.pools());
        TenantAdminBuilder::new(pools, tt.registry_url(), HeaderResolver::default())
    }

    impl Site {
        /// The tenant's admin with every permission.
        pub fn open<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side) -> Self {
            let app = builder(tt).without_auth("test: every permission").build();
            Self::new(app, tt.slug(side), String::new())
        }

        /// The same, with a `show_only` list.
        pub fn showing<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side, tables: &[&str]) -> Self {
            let app = builder(tt).show_only(tables.iter().copied());
            let app = app.without_auth("test: every permission").build();
            Self::new(app, tt.slug(side), String::new())
        }

        /// The tenant's admin as `user`, signed in.
        pub fn login<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side, user: &User) -> Self {
            let secret = SessionSecret::from_bytes(b"dyn-console-session-secret-32byt".to_vec());
            let app = builder(tt).with_session(secret.clone()).build();
            let client = TestClient::new(app.clone());
            client.force_login_tenant_user(&secret, &tt.tenant_slug(side), user, 3600);
            let name = tenant_console::COOKIE_NAME;
            let cookie = format!("{name}={}", client.cookie(name).unwrap());
            Self::new(app, tt.slug(side), cookie)
        }

        /// An admin on one tenant's pool that counts one row at most.
        pub fn capped(pool: &Pool) -> Self {
            let app = rustango::admin::Builder::new(pool.clone()).count_cap(1);
            Self::new(app.admin_prefix("").build(), "", String::new())
        }
    }
}
