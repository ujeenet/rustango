//! The pages `make:views` writes, served as its modules serve them: on every
//! backend, for one database and for tenants in both storage modes.

#![cfg(all(
    feature = "template_views",
    feature = "admin",
    feature = "config",
    feature = "tenancy"
))]

#[path = "support/made_views.rs"]
mod made_views;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt as _;
use made_views::{schemas, Gadget, Owner, Project};
use rustango::admin::{AdminUser, Builder};
use rustango::auth::decorators::login_required;
use rustango::auth::signed_cookie::SessionSecret;
use rustango::auth::AuthenticatedUser;
use rustango::core::{Column as _, Model as _};
use rustango::i18n::middleware::LocaleMiddleware;
use rustango::i18n::{tera_tags, Locale, Translator};
use rustango::sql::{Auto, FetcherPool as _, Pool, UpdaterPool as _};
use rustango::templates::views::{CreateView, DeleteView, DetailView, ListView, UpdateView};
use rustango::testkit::matrix::{drop_table, fresh_table};
use rustango::testkit::secrets;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::tri_dialect_test;
use tower::ServiceExt as _;

const CSRF: &str = "make-views-csrf-token-make-views-csrf-token-x";

struct Page {
    status: StatusCode,
    location: String,
    session: Option<String>,
    body: String,
}

struct Browser {
    app: Router,
    cookies: String,
    org: Option<String>,
    user: Option<AuthenticatedUser>,
    tenant: Option<rustango::core::tenant::TenantSlug>,
}

impl Browser {
    fn new(app: &Router) -> Self {
        Self {
            app: app.clone(),
            cookies: String::new(),
            org: None,
            user: None,
            tenant: None,
        }
    }

    async fn send(&self, method: &str, uri: &str, form: &str) -> Page {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::ACCEPT, "text/html")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(
                header::COOKIE,
                format!("rustango_csrf={CSRF}; {}", self.cookies),
            );
        if let Some(org) = &self.org {
            req = req.header("x-org", org);
        }
        let mut req = req.body(Body::from(form.to_owned())).unwrap();
        if let Some(user) = &self.user {
            req.extensions_mut().insert(user.clone());
        }
        if let Some(tenant) = &self.tenant {
            req.extensions_mut().insert(tenant.clone());
        }
        let res = self.app.clone().oneshot(req).await.unwrap();
        let head = |name: header::HeaderName| {
            res.headers()
                .get_all(name)
                .iter()
                .map(|v| v.to_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let (status, location) = (res.status(), head(header::LOCATION).join(""));
        let session = head(header::SET_COOKIE)
            .into_iter()
            .find(|c| c.starts_with("rustango_admin_session="))
            .map(|c| c.split(';').next().unwrap().to_owned());
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        Page {
            status,
            location,
            session,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    async fn get(&self, uri: &str) -> Page {
        self.send("GET", uri, "").await
    }

    async fn post(&self, uri: &str, form: &str) -> Page {
        self.send("POST", uri, &format!("_csrf={CSRF}&{form}"))
            .await
    }
}

/// `make:views Gadget` in a fresh project: its templates, with an Arabic
/// catalog, and the field lists of its module.
struct Made {
    tera: Arc<tera::Tera>,
    listed: Vec<String>,
    shown: Vec<String>,
    editable: Vec<String>,
}

fn made(args: &[&str]) -> Made {
    let p = Project::new();
    p.make_views(args).unwrap();
    let mut tera = p.tera();
    let ar = [("Save".to_owned(), "حفظ".to_owned())].into();
    let translator = Translator::new(Locale::new("en")).add_locale(Locale::new("ar"), ar);
    tera_tags::register(&mut tera, Arc::new(translator));
    Made {
        tera: Arc::new(tera),
        listed: p.list("LISTED"),
        shown: p.list("SHOWN"),
        editable: p.list("EDITABLE"),
    }
}

fn refs(names: &[String]) -> Vec<&str> {
    names.iter().map(String::as_str).collect()
}

async fn setup(pool: &Pool) {
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    rustango::testkit::add_missing_columns::<AdminUser>(pool)
        .await
        .expect("admin user columns");
    #[cfg(feature = "totp")]
    rustango::admin::totp_store::ensure_table(pool)
        .await
        .expect("totp table");
    drop_table(pool, "gadget").await;
    fresh_table::<Owner>(pool).await;
    fresh_table::<Gadget>(pool).await;
}

/// The single-database module, with the admin beside it.
fn pool_app(pool: &Pool) -> Router {
    let m = made(&["Gadget"]);
    let (schema, t) = (Gadget::SCHEMA, &m.tera);
    let (listed, shown, editable) = (refs(&m.listed), refs(&m.shown), refs(&m.editable));
    let (t, p) = (|| t.clone(), || pool.clone());
    let reads = Router::new()
        .merge(
            ListView::for_model(schema)
                .fields(&listed)
                .page_size(2)
                .allow_anonymous()
                .router("/", t(), p()),
        )
        .merge(
            DetailView::for_model(schema)
                .fields(&shown)
                .allow_anonymous()
                .router("/", t(), p()),
        );
    let writes = Router::new()
        .merge(
            CreateView::for_model(schema, &editable)
                .success_url("/gadget/{pk}")
                .allow_anonymous()
                .router("/", t(), p()),
        )
        .merge(
            UpdateView::for_model(schema, &editable)
                .success_url("/gadget/{pk}")
                .allow_anonymous()
                .router("/", t(), p()),
        )
        .merge(
            DeleteView::for_model(schema)
                .fields(&shown)
                .success_url("/gadget")
                .allow_anonymous()
                .router("/", t(), p()),
        );
    let admin = || {
        Builder::new(pool.clone())
            .admin_prefix("/admin")
            .with_session_auth(SessionSecret::from_bytes(vec![9; 32]))
    };
    Router::new()
        .nest("/gadget", reads.merge(admin().protect(writes)))
        .nest("/admin", admin().build())
        .layer(LocaleMiddleware::new(&["en", "ar"]))
}

/// A superuser row; unique per run, for the table is shared.
async fn superuser(pool: &Pool) -> AdminUser {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let pw = secrets::password("make-views");
    let mut u = AdminUser::new_with_password(format!("mv{n}"), &pw, true).unwrap();
    u.insert(pool).await.expect("seed admin");
    u
}

/// Sign in at the admin and come back to `next`.
async fn sign_in(app: &Router, user: &AdminUser, next: &str) -> Browser {
    let mut b = Browser::new(app);
    let form = format!(
        "username={}&password={}&next={}",
        user.username,
        secrets::password("make-views"),
        next.replace('/', "%2F")
    );
    let page = b.post("/admin/login", &form).await;
    assert_eq!(page.location, next, "{}: {}", page.status, page.body);
    b.cookies = page.session.expect("a session cookie");
    b
}

async fn count(pool: &Pool) -> usize {
    Gadget::objects().fetch(pool).await.expect("gadgets").len()
}

const LAMP: &str = "name=Lamp&status=live&active=true&size=3&weight=1.5\
    &made_on=2026-01-02&notes=&extra=%7B%22a%22%3A%22%3Ci%3E%22%7D&owner_id=";

/// All five pages, from the empty list to the deleted row.
async fn the_five_pages_work(pool: &Pool) {
    let app = pool_app(pool);
    let visitor = Browser::new(&app);
    let page = visitor.get("/gadget").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("Nothing here yet"), "{}", page.body);

    let owner = {
        let mut o = Owner {
            id: Auto::Unset,
            name: "Ann".into(),
        };
        o.insert(pool).await.expect("owner");
        *o.id.get().expect("pk")
    };
    let user = superuser(pool).await;
    let b = sign_in(&app, &user, "/gadget/new").await;

    let page = b.get("/gadget/new").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    for part in [
        "name=\"_csrf\"",
        "Gadget &amp; &quot;Co&quot;",
        "Extra &quot;data&quot;",
        "<option value=\"live\">Live</option>",
        "type=\"checkbox\" id=\"id_active\"",
        "type=\"number\" step=\"1\" id=\"id_size\"",
        "type=\"date\" id=\"id_made_on\"",
        "<textarea id=\"id_notes\"",
        "maxlength=\"40\"",
    ] {
        assert!(page.body.contains(part), "no {part}: {}", page.body);
    }
    for part in ["api_key", "id_score", "id_deleted_at", "id_created_at"] {
        assert!(!page.body.contains(part), "{part}: {}", page.body);
    }

    // Refused: the messages show, the input stays, nothing is written.
    let page = b.post("/gadget/new", "name=&status=live&size=x").await;
    assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(page.body.matches("class=\"field-error\"").count(), 2);
    assert!(page.body.contains("value=\"live\" selected"));
    let page = b.post("/gadget/new", "name=a&status=sold&size=1").await;
    assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY, "a choice");
    let bare = b.send("POST", "/gadget/new", LAMP).await;
    assert_eq!(bare.status, StatusCode::FORBIDDEN, "no CSRF token");
    assert_eq!(count(pool).await, 0);

    // `api_key` and `score` are no form fields, so a POST cannot set them.
    let form = format!("{LAMP}{owner}&api_key=stolen&score=99");
    let page = b.post("/gadget/new", &form).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let row = Gadget::objects().fetch(pool).await.unwrap().remove(0);
    let id = *row.id.get().expect("pk");
    assert_eq!(page.location, format!("/gadget/{id}"));
    assert_eq!((row.api_key.as_deref(), row.score), (None, 0));

    let page = visitor.get(&page.location).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    for part in [
        "Lamp",
        ">Yes</span>",
        "2026-01-02",
        "<span class=\"null\">",
        "<code>{\"a\":\"\\u003Ci\\u003E\"}</code>",
    ] {
        assert!(page.body.contains(part), "no {part}: {}", page.body);
    }
    let page = visitor.get("/gadget").await;
    let link = format!("<a href=\"/gadget/{id}\">Lamp</a>");
    assert!(page.body.contains(&link), "{}", page.body);

    let edit = format!("/gadget/{id}/edit");
    let page = b.get(&edit).await;
    assert!(page.body.contains("value=\"Lamp\""), "{}", page.body);
    assert!(
        page.body.contains("value=\"true\" checked"),
        "{}",
        page.body
    );
    // An unticked box is not sent; markup in a value is text.
    let form = "name=%3Cb%3EDesk%3C%2Fb%3E&status=draft&size=4&notes=%0Atwo%0Alines";
    let page = b.post(&edit, form).await;
    assert_eq!(page.location, format!("/gadget/{id}"), "{}", page.body);
    let page = visitor.get(&page.location).await;
    assert!(page.body.contains("&lt;b&gt;Desk"), "{}", page.body);
    assert!(!page.body.contains("<b>Desk"), "{}", page.body);
    assert!(page.body.contains(">No</span>"), "{}", page.body);

    // The form selects a stored `false` of a nullable bool, and a choice no
    // longer listed. Only plain SQL can still write that choice.
    Gadget::objects()
        .where_(Gadget::id.eq(id))
        .update()
        .set("checked", false)
        .execute(pool)
        .await
        .expect("a stored false");
    let old = "UPDATE gadget SET status = 'retired'";
    rustango::sql::raw_execute_pool(old, Vec::new(), pool)
        .await
        .expect("an old row");
    let page = b.get(&edit).await;
    for part in [
        "<option value=\"false\" selected>No</option>",
        "<option value=\"retired\" selected>retired</option>",
    ] {
        assert!(page.body.contains(part), "no {part}: {}", page.body);
    }
    // A checkbox page made by an older `make:views` sends nothing for it.
    let form = "name=%3Cb%3EDesk%3C%2Fb%3E&status=draft&size=4";
    let page = b.post(&edit, form).await;
    assert_eq!(page.location, format!("/gadget/{id}"), "{}", page.body);
    let row = Gadget::objects().fetch(pool).await.unwrap().remove(0);
    assert_eq!(row.checked, Some(false), "a stored `false` became NULL");

    let delete = format!("/gadget/{id}/delete");
    let page = b.get(&delete).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("&lt;b&gt;Desk"), "{}", page.body);
    let page = b.post(&delete, "").await;
    assert_eq!(page.location, "/gadget", "{}", page.body);
    let gone = visitor.get(&format!("/gadget/{id}")).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    for odd in ["/gadget/0", "/gadget/x", "/gadget/99999999999999999999"] {
        let page = visitor.get(odd).await;
        assert!(page.status.is_client_error(), "{odd}: {}", page.status);
    }
}

/// The pager, and the visitor's language on every page.
async fn the_pages_turn_and_translate(pool: &Pool) {
    let app = pool_app(pool);
    for name in ["one", "two", "three"] {
        let mut g = gadget(name);
        g.insert(pool).await.expect("gadget");
    }
    let visitor = Browser::new(&app);
    let page = visitor.get("/gadget").await;
    assert!(page.body.contains("href=\"?page=2\""), "{}", page.body);
    assert!(page.body.contains("1 / 2"), "{}", page.body);
    assert!(page.body.contains("<html lang=\"en\" dir=\"ltr\">"));
    let page = visitor.get("/gadget?page=2").await;
    assert!(page.body.contains("three"), "{}", page.body);

    let user = superuser(pool).await;
    let mut b = sign_in(&app, &user, "/gadget").await;
    b.cookies.push_str("; django_language=ar");
    let rows = Gadget::objects().fetch(pool).await.unwrap();
    let id = rows[0].id.get().expect("pk");
    let edit = format!("/gadget/{id}/edit");
    for uri in [
        "/gadget",
        "/gadget/new",
        &format!("/gadget/{id}"),
        &edit,
        &format!("/gadget/{id}/delete"),
    ] {
        let page = b.get(uri).await;
        assert_eq!(page.status, StatusCode::OK, "{uri}: {}", page.body);
        assert!(
            page.body.contains("<html lang=\"ar\" dir=\"rtl\">"),
            "{uri}: {}",
            page.body
        );
    }
    let page = b.get(&edit).await;
    assert!(page.body.contains(">حفظ</button>"), "{}", page.body);

    // A one-line input would drop the line break on the next save.
    let mut g = gadget("two\nlines");
    g.insert(pool).await.expect("gadget");
    let edit = format!("/gadget/{}/edit", g.id.get().expect("pk"));
    let page = b.get(&edit).await;
    assert!(
        page.body.contains("<textarea id=\"id_name\""),
        "{}",
        page.body
    );
}

fn gadget(name: &str) -> Gadget {
    Gadget {
        id: Auto::Unset,
        name: name.into(),
        status: "live".into(),
        active: true,
        size: 1,
        weight: None,
        made_on: None,
        notes: None,
        extra: None,
        checked: None,
        owner_id: None,
        api_key: Some("very-secret".into()),
        score: 0,
        created_at: Auto::Unset,
        deleted_at: None,
    }
}

/// `Builder::protect`: only a live superuser session writes.
async fn only_a_superuser_writes(pool: &Pool) {
    let app = pool_app(pool);
    let mut g = gadget("kept");
    g.insert(pool).await.expect("gadget");
    let id = *g.id.get().expect("pk");
    let (edit, delete) = (format!("/gadget/{id}/edit"), format!("/gadget/{id}/delete"));

    let visitor = Browser::new(&app);
    let login = "/admin/login?next=%2Fgadget%2Fnew%3Fa%3D1";
    let page = visitor.get("/gadget/new?a=1").await;
    assert_eq!(
        (page.status, &*page.location),
        (StatusCode::SEE_OTHER, login)
    );
    for uri in ["/gadget/new", &edit, &delete] {
        let page = visitor.post(uri, LAMP).await;
        assert_eq!(page.location, "/admin/login", "{uri}: {}", page.status);
    }
    let mut forged = Browser::new(&app);
    forged.cookies = "rustango_admin_session=eyJhIjoxfQ.AAAA".into();
    assert_eq!(forged.post(&delete, "").await.location, "/admin/login");

    // The user's row is read each time, so a lost right counts at once.
    let mut user = superuser(pool).await;
    let b = sign_in(&app, &user, "/gadget").await;
    assert_eq!(b.get(&edit).await.status, StatusCode::OK);
    user.is_superuser = false;
    user.save(pool).await.expect("demote");
    for page in [b.get(&edit).await, b.post(&delete, "").await] {
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.location);
    }
    user.is_superuser = true;
    user.active = false;
    user.save(pool).await.expect("deactivate");
    let page = b.post(&delete, "").await;
    assert_eq!(page.location, "/admin/login", "{}", page.status);

    assert_eq!(count(pool).await, 1);
    // Reading stays open.
    let page = visitor.get(&format!("/gadget/{id}")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains("very-secret"), "{}", page.body);
}

/// The writes it guards run as the signed-in user, and it guards only the
/// router it was given.
async fn protect_wraps_only_its_router(pool: &Pool) {
    use axum::routing::get;
    let builder = Builder::new(pool.clone())
        .admin_prefix("/office")
        .with_session_auth(SessionSecret::from_bytes(vec![9; 32]));
    let guarded = Router::new().route("/in", get(|| async { "in" }));
    let app = builder
        .protect(guarded)
        .route("/out", get(|| async { "out" }));
    let b = Browser::new(&app);
    assert_eq!(b.get("/in").await.location, "/office/login?next=%2Fin");
    assert_eq!(b.get("/out").await.body, "out");
    assert_eq!(b.get("/none").await.status, StatusCode::NOT_FOUND);
    // Nothing to guard is no error.
    let _ = builder.protect(Router::new());
    let no_login = Builder::new(pool.clone());
    let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        no_login.protect(Router::new().route("/", get(|| async { "" })))
    }));
    assert!(refused.is_err(), "no login to ask for");
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        the_five_pages_work,
        the_pages_turn_and_translate,
        only_a_superuser_writes,
        protect_wraps_only_its_router,
    ],
}

/// The tenant module.
fn tenant_app<DB: rustango::tenancy::TenantDb>(tt: &TwoTenants<DB>) -> Router {
    use rustango::tenancy::{session, ChainResolver, HeaderResolver};
    let m = made(&["Gadget", "--tenant"]);
    let (schema, t) = (Gadget::SCHEMA, &m.tera);
    let (listed, shown, editable) = (refs(&m.listed), refs(&m.shown), refs(&m.editable));
    let ctx = Arc::new(rustango::tenancy::extractors::TenantContext::new(
        Arc::clone(tt.pools()),
        ChainResolver::new().push(HeaderResolver::default()),
        session::SessionSecret::from_bytes(vec![3; 32]),
        session::SessionSecret::from_bytes(vec![4; 32]),
    ));
    Router::new()
        .merge(
            ListView::for_model(schema)
                .fields(&listed)
                .permissions_for_model()
                .tenant_router("/gadget", t.clone()),
        )
        .merge(
            DetailView::for_model(schema)
                .fields(&shown)
                .permissions_for_model()
                .tenant_router("/gadget", t.clone()),
        )
        .merge(
            CreateView::for_model(schema, &editable)
                .success_url("/gadget/{pk}")
                .permissions_for_model()
                .tenant_router("/gadget", t.clone()),
        )
        .merge(
            UpdateView::for_model(schema, &editable)
                .success_url("/gadget/{pk}")
                .permissions_for_model()
                .tenant_router("/gadget", t.clone()),
        )
        .merge(
            DeleteView::for_model(schema)
                .fields(&shown)
                .success_url("/gadget")
                .permissions_for_model()
                .tenant_router("/gadget", t.clone()),
        )
        .route_layer(login_required("/login"))
        .layer(LocaleMiddleware::new(&["en", "ar"]))
        .layer(axum::Extension(ctx))
}

/// Each page asks for a login, then its codename, and stays in its tenant.
async fn tenant_pages_stay_home<DB: rustango::tenancy::TenantDb>(tt: &TwoTenants<DB>) {
    use rustango::auth::permissions::{set_user_perm, Grantor, UserId};
    tt.create_tables(&schemas()).await.expect("tables");
    let app = tenant_app(tt);
    let on = |side: Side| {
        let mut b = Browser::new(&app);
        b.org = Some(tt.slug(side).to_owned());
        b
    };
    let visitor = on(Side::A);
    let page = visitor.get("/gadget/new").await;
    assert_eq!(page.location, "/login?next=%2Fgadget%2Fnew");
    let page = visitor.post("/gadget/new", LAMP).await;
    assert!(page.location.starts_with("/login"), "{}", page.status);

    let mut users = Vec::new();
    for side in [Side::A, Side::B] {
        let pw = secrets::password("make-views");
        let mut seeded = tt.seed_users(side, &["ann"], &pw).await.expect("users");
        let id = *seeded.remove(0).id.get().expect("pk");
        let mut b = on(side);
        b.user = Some(AuthenticatedUser::new(
            rustango::auth::UserId::new(id),
            "ann",
        ));
        b.tenant = Some(tt.tenant_slug(side));
        users.push((id, b));
    }
    let (ann, a) = &users[0];
    let (bob, b) = &users[1];
    let grant = |side: Side, id: i64, action: &'static str| async move {
        let pool = tt.pool(side).await.expect("pool");
        let codename = format!("gadget.{action}");
        set_user_perm(Grantor::System, UserId::new(id), &codename, true, &pool)
            .await
            .expect("grant");
    };
    for uri in ["/gadget", "/gadget/new", "/gadget/1"] {
        assert_eq!(a.get(uri).await.status, StatusCode::FORBIDDEN, "{uri}");
    }
    grant(Side::A, *ann, "view").await;
    assert_eq!(a.get("/gadget").await.status, StatusCode::OK);
    let page = a.post("/gadget/new", LAMP).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "`view` does not add");

    grant(Side::A, *ann, "add").await;
    let page = a.post("/gadget/new", LAMP).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let row = page.location.clone();
    let page = a.get(&row).await;
    assert!(page.body.contains("Lamp"), "{}", page.body);
    for tail in ["edit", "delete"] {
        let page = a.post(&format!("{row}/{tail}"), LAMP).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{tail}");
    }

    // B may do everything, in B.
    for action in ["view", "add", "change", "delete"] {
        grant(Side::B, *bob, action).await;
    }
    let page = b.get("/gadget").await;
    assert!(page.body.contains("Nothing here yet"), "{}", page.body);
    assert_eq!(b.get(&row).await.status, StatusCode::NOT_FOUND);
    for tail in ["edit", "delete"] {
        let page = b.post(&format!("{row}/{tail}"), LAMP).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{tail}");
    }
    // B's user on A's address is a visitor there.
    let mut stray = Browser::new(&app);
    stray.org = Some(tt.slug(Side::A).to_owned());
    stray.user.clone_from(&b.user);
    stray.tenant.clone_from(&b.tenant);
    let page = stray.get(&row).await;
    assert_ne!(page.status, StatusCode::OK);
    assert!(!page.body.contains("Lamp"), "{}", page.body);

    grant(Side::A, *ann, "delete").await;
    let page = a.post(&format!("{row}/delete"), "").await;
    assert_eq!(page.location, "/gadget", "{}", page.status);
}

rustango::two_tenants_test! { scenarios: [tenant_pages_stay_home] }
