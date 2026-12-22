//! SSO link table, provider reads and exact matching on every backend.

#![cfg(all(feature = "sso", feature = "tenancy"))]

use rustango::auth::oauth2::NormalizedUser;
use rustango::auth::sso::link::{
    create_link, linked_user, sign_in, Account, AccountLookup, EmailLookup, LinkRefusal, SsoLink,
};
use rustango::auth::sso::{list_enabled, resolve_by_slug, LinkSource, ProviderKey, SsoProvider};
use rustango::orm::casts::{Cast, EncryptedString};
use rustango::sql::{Auto, Pool};
#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use rustango::{tri_dialect_test, Model};

#[path = "support/member_sign_in.rs"]
mod member_sign_in;
use member_sign_in::{find_or_provision_app_member, MemberSignIn};

/// `rustango_sso_providers` as deployed before `allow_email_link` existed.
#[derive(Model, Debug, Clone)]
#[rustango(table = "rustango_sso_providers", managed = false)]
#[allow(dead_code)]
pub struct LegacyProvider {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64, unique)]
    pub slug: String,
    #[rustango(max_length = 150)]
    pub label: String,
    #[rustango(max_length = 32)]
    pub kind: String,
    #[rustango(max_length = 255)]
    pub issuer_url: Option<String>,
    #[rustango(max_length = 255)]
    pub client_id: String,
    #[rustango(max_length = 1024)]
    pub client_secret: Cast<EncryptedString>,
    pub enabled: bool,
    pub sort_order: i32,
    #[rustango(max_length = 255)]
    pub scopes: Option<String>,
    #[rustango(auto_now_add)]
    pub created_at: Auto<chrono::DateTime<chrono::Utc>>,
    #[rustango(auto_now)]
    pub updated_at: Auto<chrono::DateTime<chrono::Utc>>,
}

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::drop_table;
    std::env::set_var("RUSTANGO_SECRET_KEY", "sso-link-tri-key");
    drop_table(pool, "rustango_sso_links").await;
    rustango::testkit::matrix::fresh_table::<SsoProvider>(pool).await;
    rustango::auth::sso::link::ensure_table(pool)
        .await
        .expect("links table");
    // `rustango_users` and the permission tables are shared with other
    // suites (and FK targets): create what is missing, never drop them.
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
}

fn profile(sub: &str, email: &str) -> NormalizedUser {
    {
        let mut v = NormalizedUser::new("oidc", sub);
        v.email = Some(email.into());
        v.email_verified = true;
        v.raw = serde_json::json!({});
        v
    }
}

fn app_key() -> ProviderKey {
    ProviderKey::app("https://idp.example").unwrap()
}

/// One fake account, returned for any id or email.
struct One(Option<Account>);

impl AccountLookup for One {
    async fn by_id(&self, _id: i64) -> Result<Option<Account>, String> {
        Ok(self.0)
    }
    async fn by_email(&self, _email: &str) -> Result<EmailLookup, String> {
        Ok(self.0.map_or(EmailLookup::Missing, EmailLookup::Found))
    }
}

/// `by_id` always fails, like a pool timeout.
struct Broken;

impl AccountLookup for Broken {
    async fn by_id(&self, _id: i64) -> Result<Option<Account>, String> {
        Err("pool timed out".into())
    }
    async fn by_email(&self, _email: &str) -> Result<EmailLookup, String> {
        Err("pool timed out".into())
    }
}

/// A concurrent first login: links the identity while this one looks up the email.
struct Racing<'a> {
    pool: &'a Pool,
    key: ProviderKey,
    subject: &'static str,
}

impl AccountLookup for Racing<'_> {
    async fn by_id(&self, id: i64) -> Result<Option<Account>, String> {
        Ok(Some(Account::new(id, false, true)))
    }
    async fn by_email(&self, _email: &str) -> Result<EmailLookup, String> {
        create_link(self.pool, &self.key, self.subject, 7)
            .await
            .unwrap();
        Ok(EmailLookup::Found(Account::new(7, false, true)))
    }
}

async fn provider(pool: &Pool, slug: &str, allow_email_link: bool) {
    let mut p = SsoProvider::new(slug, "oidc", "cid", "s3cret");
    p.label = format!("Sign in with {slug}");
    p.issuer_url = Some("https://idp.example".into());
    p.sort_order = 3;
    p.scopes = Some("openid email".into());
    p.allow_email_link = allow_email_link;
    p.insert(pool).await.expect("insert provider");
}

async fn user(pool: &Pool, name: &str, email: &str) -> i64 {
    let mut u = rustango::testkit::user();
    u.username = name.into();
    u.email = Some(email.into());
    u.insert(pool).await.expect("insert user");
    u.id.get().copied().unwrap()
}

/// Slugs `check --deploy` reports for this tenant's own providers.
async fn tenant_stranded(pool: &Pool) -> Vec<String> {
    let found = rustango::testkit::sso_check::tenant_providers(pool)
        .await
        .unwrap();
    found.into_iter().map(|s| s.slug).collect()
}

/// Slugs `check --deploy` reports for the shared providers in this tenant.
#[cfg(feature = "admin-sso")]
async fn shared_stranded(registry: &Pool, tenant: &Pool) -> Vec<String> {
    use rustango::testkit::sso_check::{shared_providers, SharedProviders};
    let shared = SharedProviders::load(registry).await.unwrap();
    let found = shared_providers(&shared, tenant).await.unwrap();
    let mut slugs: Vec<String> = found.into_iter().map(|s| s.slug).collect();
    slugs.sort();
    slugs
}

async fn key_matches_every_part(pool: &Pool) {
    provider(pool, "corp", false).await;
    let p = resolve_by_slug(pool, "corp", "https://x/cb".into())
        .await
        .unwrap()
        .unwrap();
    let tenant = p.key(LinkSource::Tenant);
    create_link(pool, &tenant, "sub-1", 41).await.unwrap();
    let got = |k: ProviderKey, s: &'static str| async move {
        linked_user(pool, &k, s).await.unwrap().map(|l| l.user_id)
    };
    assert_eq!(got(tenant.clone(), "sub-1").await, Some(41));
    assert_eq!(got(tenant.clone(), "sub-2").await, None);
    for other in [
        p.key(LinkSource::Shared),
        p.key(LinkSource::Admin),
        app_key(),
    ] {
        assert_eq!(got(other, "sub-1").await, None);
    }
    assert!(
        create_link(pool, &tenant, "sub-1", 42).await.is_err(),
        "(provider, subject) is unique"
    );
}

async fn subject_match_is_exact(pool: &Pool) {
    let key = app_key();
    create_link(pool, &key, "Sub-A", 1).await.unwrap();
    // A case variant is a different subject, and may hold its own link.
    assert!(linked_user(pool, &key, "sub-a").await.unwrap().is_none());
    create_link(pool, &key, "sub-a", 2).await.unwrap();
    for (s, id) in [("Sub-A", 1), ("sub-a", 2)] {
        let got = linked_user(pool, &key, s).await.unwrap().map(|l| l.user_id);
        assert_eq!(got, Some(id), "{s}");
    }
}

async fn email_match_is_exact(pool: &Pool) {
    let key = app_key();
    // Unique per run: the shared user table keeps earlier runs' rows.
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let jose = user(pool, &format!("jose{n}"), &format!("Jose{n}@Example.com")).await;
    // ASCII case is ignored, whatever the stored case.
    let p = profile("g-jose", &format!("jose{n}@example.com"));
    assert_eq!(
        find_or_provision_app_member(pool, &key, true, &p, false).await,
        Ok(MemberSignIn::Member(jose))
    );
    // An accent is not: never a link to `jose`, never a second account the
    // database would call the same.
    let p = profile("g-accent", &format!("josé{n}@example.com"));
    let got = find_or_provision_app_member(pool, &key, true, &p, true).await;
    if pool.dialect().kind() == rustango::sql::DialectKind::Mysql {
        assert_eq!(got, Ok(MemberSignIn::NotLinked), "ai_ci collides");
    } else {
        assert!(
            matches!(got, Ok(MemberSignIn::Member(id)) if id != jose),
            "a distinct email here: {got:?}"
        );
    }
}

async fn a_failing_user_lookup_keeps_the_link(pool: &Pool) {
    let key = app_key();
    create_link(pool, &key, "sub-keep", 3).await.unwrap();
    assert!(matches!(
        sign_in(
            pool,
            &key,
            false,
            &profile("sub-keep", "k@example.com"),
            &Broken
        )
        .await,
        Err(LinkRefusal::Storage(_))
    ));
    assert!(linked_user(pool, &key, "sub-keep").await.unwrap().is_some());
}

async fn issuer_case_is_part_of_the_key(pool: &Pool) {
    let upper = ProviderKey::app("https://IDP.example").unwrap();
    let lower = ProviderKey::app("https://idp.example").unwrap();
    create_link(pool, &upper, "sub", 1).await.unwrap();
    create_link(pool, &lower, "sub", 2).await.unwrap();
    for (k, id) in [(&upper, 1), (&lower, 2)] {
        assert_eq!(
            linked_user(pool, k, "sub")
                .await
                .unwrap()
                .map(|l| l.user_id),
            Some(id)
        );
    }
}

async fn a_hand_made_link_gets_its_key(pool: &Pool) {
    use rustango::sql::FetcherPool as _;
    let key = app_key();
    let mut row = SsoLink {
        id: Auto::default(),
        provider_source: "app".into(),
        provider_id: 0,
        issuer: key.issuer().to_owned(),
        subject: "sub-hand".into(),
        key_sha256: "stale".into(),
        user_id: 8,
        created_at: Auto::default(),
        provisioned: false,
        last_used_at: None,
    };
    row.insert(pool).await.unwrap();
    let ok = One(Some(Account::new(8, false, true)));
    let p = profile("sub-hand", "h@example.com");
    assert_eq!(sign_in(pool, &key, false, &p, &ok).await.unwrap(), 8);
    let stored = SsoLink::objects().fetch(pool).await.unwrap();
    assert_eq!(
        stored[0].key_sha256,
        rustango::auth::sso::link::key_sha256(key.issuer(), "sub-hand")
    );
}

async fn a_concurrent_first_login_reuses_the_link(pool: &Pool) {
    let key = app_key();
    let racing = Racing {
        pool,
        key: key.clone(),
        subject: "sub-race",
    };
    let p = profile("sub-race", "race@example.com");
    assert_eq!(sign_in(pool, &key, true, &p, &racing).await.unwrap(), 7);
}

async fn sign_in_rules(pool: &Pool) {
    let key = app_key();
    let ann = |privileged, active| One(Some(Account::new(7, privileged, active)));
    let p = profile("sub-ann", "Ann@Example.com");
    assert!(matches!(
        sign_in(pool, &key, false, &p, &ann(false, true)).await,
        Err(LinkRefusal::EmailLinkDisabled)
    ));
    assert!(matches!(
        sign_in(pool, &key, true, &p, &ann(true, true)).await,
        Err(LinkRefusal::Privileged)
    ));
    assert!(matches!(
        sign_in(pool, &key, true, &p, &ann(false, false)).await,
        Err(LinkRefusal::Inactive)
    ));
    let mut unverified = p.clone();
    unverified.email_verified = false;
    assert!(matches!(
        sign_in(pool, &key, true, &unverified, &ann(false, true)).await,
        Err(LinkRefusal::Unverified)
    ));
    assert!(matches!(
        sign_in(
            pool,
            &key,
            true,
            &profile("", "a@example.com"),
            &ann(false, true)
        )
        .await,
        Err(LinkRefusal::NoSubject)
    ));
    assert!(linked_user(pool, &key, "sub-ann").await.unwrap().is_none());
    assert_eq!(
        sign_in(pool, &key, true, &p, &ann(false, true))
            .await
            .unwrap(),
        7
    );
    // Linked: the email no longer matters.
    let p = profile("sub-ann", "someone-else@example.com");
    assert_eq!(
        sign_in(pool, &key, false, &p, &ann(false, true))
            .await
            .unwrap(),
        7
    );
    // A linked but inactive account is refused.
    assert!(matches!(
        sign_in(pool, &key, false, &p, &ann(false, false)).await,
        Err(LinkRefusal::Inactive)
    ));
}

async fn a_link_to_a_deleted_user_is_dropped(pool: &Pool) {
    let key = app_key();
    create_link(pool, &key, "sub-gone", 99).await.unwrap();
    let p = profile("sub-gone", "new@example.com");
    assert!(matches!(
        sign_in(pool, &key, false, &p, &One(None)).await,
        Err(LinkRefusal::NoAccount(_))
    ));
    assert!(linked_user(pool, &key, "sub-gone").await.unwrap().is_none());
}

/// Backdate a link, as one made for an earlier user with the same id.
async fn age_link(pool: &Pool, subject: &str) {
    age_link_by(pool, subject, chrono::TimeDelta::days(365)).await;
}

async fn age_link_by(pool: &Pool, subject: &str, by: chrono::TimeDelta) {
    use rustango::sql::UpdaterPool as _;
    SsoLink::objects()
        .filter("subject", subject.to_owned())
        .update()
        .set("created_at", chrono::Utc::now() - by)
        .execute(pool)
        .await
        .unwrap();
}

/// The stale-link policy is process-wide; the SQLite arm takes no live lock.
fn policy_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// A link older than its account: by default it is deleted and sign-in goes
/// on as if unlinked; with `StaleLinks::Warn` it warns and still signs in
/// (an imported `created_at` looks the same).
async fn a_link_older_than_its_account(pool: &Pool) {
    use chrono::{TimeDelta, Utc};
    use rustango::auth::sso::link::{set_stale_links, StaleLinks};
    let _g = policy_lock().lock().await;
    let key = app_key();
    let p = profile("sub-old", "new@example.com");
    let reused = Account::new(42, false, true).with_created_at(Utc::now());
    assert_eq!(
        rustango::auth::sso::link::stale_links(),
        StaleLinks::Drop,
        "the default"
    );

    set_stale_links(StaleLinks::Warn);
    create_link(pool, &key, "sub-old", 42).await.unwrap();
    age_link(pool, "sub-old").await;
    // `tenancy` brings `runtime`, so the subscriber is always there.
    let logs = {
        use tracing::instrument::WithSubscriber as _;
        let buf = rustango::testkit::CaptureWriter::default();
        let sink = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || sink.clone())
            .with_max_level(tracing::Level::WARN)
            .finish();
        let got = sign_in(pool, &key, false, &p, &One(Some(reused)))
            .with_subscriber(subscriber)
            .await;
        assert_eq!(got.unwrap(), 42, "Warn keeps signing in");
        buf.contents()
    };
    assert!(
        logs.contains("older than its account") && logs.contains("42"),
        "{logs}"
    );
    assert!(linked_user(pool, &key, "sub-old").await.unwrap().is_some());

    set_stale_links(StaleLinks::Drop);
    let dropped = sign_in(pool, &key, false, &p, &One(Some(reused))).await;
    assert!(
        matches!(dropped, Err(LinkRefusal::EmailLinkDisabled)),
        "{dropped:?}"
    );
    assert!(linked_user(pool, &key, "sub-old").await.unwrap().is_none());

    // Within the hour of clock skew a link is not stale.
    create_link(pool, &key, "sub-skew", 44).await.unwrap();
    age_link_by(pool, "sub-skew", TimeDelta::minutes(30)).await;
    let skewed = Account::new(44, false, true).with_created_at(Utc::now());
    let p4 = profile("sub-skew", "skew@example.com");
    assert_eq!(
        sign_in(pool, &key, false, &p4, &One(Some(skewed)))
            .await
            .unwrap(),
        44
    );

    // A link made after its account still signs in.
    create_link(pool, &key, "sub-new", 43).await.unwrap();
    let older = Account::new(43, false, true).with_created_at(Utc::now() - TimeDelta::days(1));
    let p2 = profile("sub-new", "x@example.com");
    assert_eq!(
        sign_in(pool, &key, false, &p2, &One(Some(older)))
            .await
            .unwrap(),
        43
    );

    // The built-in tenant lookup passes the user's `created_at`.
    // `rustango_users` outlives the run: a fresh name each time.
    let name = format!("stale-{}", Utc::now().timestamp_micros());
    let email = format!("{name}@example.com");
    let uid = user(pool, &name, &email).await;
    create_link(pool, &key, "sub-tenant", uid).await.unwrap();
    age_link(pool, "sub-tenant").await;
    let p3 = profile("sub-tenant", &email);
    let got = find_or_provision_app_member(pool, &key, false, &p3, false).await;
    assert!(matches!(got, Ok(MemberSignIn::NotLinked)), "{got:?}");
    assert!(linked_user(pool, &key, "sub-tenant")
        .await
        .unwrap()
        .is_none());
}

/// A tenant user and a link to it, with fresh names; `(id, subject, email)`.
async fn user_with_link(pool: &Pool, tag: &str) -> (i64, String, String) {
    let name = format!("{tag}-{}", chrono::Utc::now().timestamp_micros());
    let email = format!("{name}@example.com");
    let uid = user(pool, &name, &email).await;
    let sub = format!("sub-{name}");
    create_link(pool, &app_key(), &sub, uid).await.unwrap();
    (uid, sub, email)
}

/// Whether `sub` still signs in as `uid` through its link.
async fn signs_in(pool: &Pool, sub: &str, email: &str, uid: i64) -> bool {
    let got =
        find_or_provision_app_member(pool, &app_key(), false, &profile(sub, email), false).await;
    match got {
        Ok(MemberSignIn::Member(id)) => id == uid,
        Ok(MemberSignIn::NotLinked) => false,
        other => panic!("{other:?}"),
    }
}

/// Editing `created_at` (a backfill, an import fix-up) keeps the user's
/// links: the stale check reads the framework's `joined_at`.
async fn editing_created_at_keeps_the_link(pool: &Pool) {
    use rustango::auth::User;
    use rustango::sql::UpdaterPool as _;
    let _g = policy_lock().lock().await;
    let (uid, sub, email) = user_with_link(pool, "edited").await;
    User::objects()
        .filter("id", uid)
        .update()
        .set(
            "created_at",
            chrono::Utc::now() + chrono::TimeDelta::days(2),
        )
        .execute(pool)
        .await
        .unwrap();
    assert!(
        signs_in(pool, &sub, &email, uid).await,
        "the link was dropped"
    );
    assert!(linked_user(pool, &app_key(), &sub).await.unwrap().is_some());
}

/// A new user under a deleted user's id gets a newer `joined_at`, so the
/// old user's link is dropped, not inherited.
async fn a_reused_id_drops_the_link(pool: &Pool) {
    use rustango::auth::User;
    use rustango::sql::FetcherPool as _;
    let _g = policy_lock().lock().await;
    let (uid, sub, email) = user_with_link(pool, "reused").await;
    age_link_by(pool, &sub, chrono::TimeDelta::days(1)).await;
    joined_back(pool, uid, chrono::TimeDelta::days(2)).await;
    {
        use rustango::sql::UpdaterPool as _;
        User::objects()
            .filter("id", uid)
            .update()
            .set(
                "created_at",
                chrono::Utc::now() - chrono::TimeDelta::days(2),
            )
            .execute(pool)
            .await
            .unwrap();
    }
    assert!(
        signs_in(pool, &sub, &email, uid).await,
        "the first user's link"
    );
    let old = User::objects()
        .filter("id", uid)
        .fetch(pool)
        .await
        .unwrap()
        .remove(0);
    assert!(old.joined().is_some(), "joined_at is read back");
    old.delete(pool).await.unwrap();
    // Same id and the same (copied) created_at: only joined_at tells them apart.
    let mut again = rustango::testkit::user();
    again.id = Auto::Set(uid);
    again.username = old.username.clone();
    again.email = old.email.clone();
    again.created_at = old.created_at;
    again.insert(pool).await.unwrap();
    assert!(
        !signs_in(pool, &sub, &email, uid).await,
        "the earlier user's link signed in"
    );
    assert!(linked_user(pool, &app_key(), &sub).await.unwrap().is_none());
}

async fn manage(pool: &Pool, args: &[&str]) -> Result<String, String> {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut buf: Vec<u8> = Vec::new();
    rustango::manage::migrate::run_with_writer(
        pool,
        dir.path(),
        args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
        &mut buf,
    )
    .await
    .map(|()| String::from_utf8_lossy(&buf).into_owned())
    .map_err(|e| e.to_string())
}

/// `uid`'s user row and `sub`'s link from a full dump, then deleted, so a
/// load puts them back.
async fn dump_and_delete(pool: &Pool, uid: i64, sub: &str) -> Vec<serde_json::Value> {
    use rustango::auth::User;
    use rustango::sql::FetcherPool as _;
    let out = manage(
        pool,
        &[
            "dumpdata",
            "--model",
            "tenancy.User",
            "--model",
            "sso.SsoLink",
        ],
    )
    .await
    .expect("dumpdata");
    let all: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
    let mine: Vec<serde_json::Value> = all
        .into_iter()
        .filter(|e| match e["model"].as_str() {
            Some("tenancy.User") => e["pk"] == uid,
            Some("sso.SsoLink") => e["fields"]["subject"] == sub,
            _ => false,
        })
        .collect();
    assert_eq!(mine.len(), 2, "{mine:?}");
    for l in SsoLink::objects()
        .filter("subject", sub.to_owned())
        .fetch(pool)
        .await
        .unwrap()
    {
        l.delete(pool).await.unwrap();
    }
    for u in User::objects().filter("id", uid).fetch(pool).await.unwrap() {
        u.delete(pool).await.unwrap();
    }
    mine
}

async fn load(pool: &Pool, fixture: &[serde_json::Value]) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("fixture.json");
    std::fs::write(&path, serde_json::to_string(fixture).unwrap()).unwrap();
    manage(pool, &["loaddata", path.to_str().unwrap(), "--fail-fast"])
        .await
        .expect("loaddata");
}

/// A dump of a user and its link loads back with the link working: the
/// dump carries `joined_at`, so the DB default does not stamp it now.
async fn loaddata_keeps_a_user_and_its_link(pool: &Pool) {
    let _g = policy_lock().lock().await;
    let (uid, sub, email) = user_with_link(pool, "dumped").await;
    age_link_by(pool, &sub, chrono::TimeDelta::days(3)).await;
    joined_back(pool, uid, chrono::TimeDelta::days(4)).await;
    let fixture = dump_and_delete(pool, uid, &sub).await;
    assert!(
        fixture
            .iter()
            .any(|e| e["fields"].get("joined_at").is_some()),
        "{fixture:?}"
    );
    load(pool, &fixture).await;
    assert!(
        signs_in(pool, &sub, &email, uid).await,
        "the loaded link was dropped"
    );
}

/// A dump from before `joined_at` existed: the load copies `created_at`,
/// as the upgrade did, so the link still signs in.
async fn loaddata_of_an_older_dump_keeps_the_link(pool: &Pool) {
    let _g = policy_lock().lock().await;
    let (uid, sub, email) = user_with_link(pool, "olddump").await;
    age_link_by(pool, &sub, chrono::TimeDelta::days(3)).await;
    let mut fixture = dump_and_delete(pool, uid, &sub).await;
    for e in &mut fixture {
        let f = e["fields"].as_object_mut().unwrap();
        if f.remove("joined_at").is_some() {
            let at = chrono::Utc::now() - chrono::TimeDelta::days(4);
            f.insert("created_at".into(), serde_json::json!(at.to_rfc3339()));
        }
    }
    load(pool, &fixture).await;
    assert!(
        signs_in(pool, &sub, &email, uid).await,
        "the loaded link was dropped"
    );
}

/// Move `uid`'s `joined_at` back by `by`, as an import of an older account would.
async fn joined_back(pool: &Pool, uid: i64, by: chrono::TimeDelta) {
    use rustango::auth::User;
    use rustango::sql::UpdaterPool as _;
    User::objects()
        .filter("id", uid)
        .update()
        .set("joined_at", chrono::Utc::now() - by)
        .execute(pool)
        .await
        .unwrap();
}

/// A row written without `joined_at` (an old release mid-upgrade) gets the
/// database clock, in UTC: MySQL's `CURRENT_TIMESTAMP` follows the session
/// time zone, which the framework's connections pin to UTC.
async fn the_db_default_joined_at_is_utc(pool: &Pool) {
    use rustango::auth::User;
    use rustango::sql::FetcherPool as _;
    let name = format!("rawjoin-{}", chrono::Utc::now().timestamp_micros());
    rustango::sql::raw_execute_pool(
        &format!(
            "INSERT INTO rustango_users (username, password_hash, is_superuser, active, \
             created_at, data) VALUES ('{name}', '', false, true, '2020-01-01 00:00:00', '{{}}')"
        ),
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    let u = User::objects()
        .filter("username", name)
        .fetch(pool)
        .await
        .unwrap()
        .remove(0);
    let joined = u.joined().expect("joined_at is read back");
    let off = (chrono::Utc::now() - joined).num_minutes().abs();
    assert!(off < 60, "joined_at {joined} is {off} min off UTC now");
}

/// `check --deploy` counts the links a sign-in would drop.
async fn check_counts_links_older_than_their_user(pool: &Pool) {
    use rustango::testkit::sso_check::tenant_stale_links;
    let _g = policy_lock().lock().await;
    let before = tenant_stale_links(pool).await.unwrap();
    let (_, sub, _) = user_with_link(pool, "counted").await;
    assert_eq!(
        tenant_stale_links(pool).await.unwrap(),
        before,
        "a fresh link counted"
    );
    age_link_by(pool, &sub, chrono::TimeDelta::days(2)).await;
    assert_eq!(tenant_stale_links(pool).await.unwrap(), before + 1);
}

async fn provider_changes_drop_links(pool: &Pool) {
    use rustango::sql::FetcherPool as _;
    let key_of = |slug: &'static str| async move {
        resolve_by_slug(pool, slug, "https://x/cb".into())
            .await
            .unwrap()
            .unwrap()
            .key(LinkSource::Tenant)
    };
    provider(pool, "one", false).await;
    provider(pool, "two", false).await; // same issuer, another id
    create_link(pool, &key_of("one").await, "sub-x", 5)
        .await
        .unwrap();
    assert!(linked_user(pool, &key_of("two").await, "sub-x")
        .await
        .unwrap()
        .is_none());
    // Repoint "one" at another issuer: its old link no longer applies.
    let mut row = SsoProvider::objects()
        .filter("slug", "one")
        .fetch(pool)
        .await
        .unwrap()
        .remove(0);
    row.issuer_url = Some("https://other.example".into());
    row.save(pool).await.unwrap();
    assert!(linked_user(pool, &key_of("one").await, "sub-x")
        .await
        .unwrap()
        .is_none());
}

async fn resolve_reads_row_secret_and_flag(pool: &Pool) {
    provider(pool, "corp", true).await;
    provider(pool, "plain", false).await;
    let p = resolve_by_slug(pool, "corp", "https://x/cb".into())
        .await
        .unwrap()
        .unwrap();
    assert!(p.allow_email_link);
    assert_eq!(p.sso.client_secret, "s3cret");
    assert_eq!(p.sso.issuer_url.as_deref(), Some("https://idp.example"));
    assert_eq!(
        p.sso.scopes,
        Some(vec!["openid".to_owned(), "email".to_owned()])
    );
    let plain = resolve_by_slug(pool, "plain", "https://x/cb".into())
        .await
        .unwrap()
        .unwrap();
    assert!(!plain.allow_email_link);
    assert_eq!(list_enabled(pool, "/login").await.len(), 2);
}

async fn a_table_without_the_flag_still_serves_logins(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<LegacyProvider>(pool).await;
    let mut p = LegacyProvider {
        id: Auto::default(),
        slug: "old".into(),
        label: "Old".into(),
        kind: "oidc".into(),
        issuer_url: Some("https://idp.example".into()),
        client_id: "cid".into(),
        client_secret: Cast::new("s3cret".into()),
        enabled: true,
        sort_order: 0,
        scopes: None,
        created_at: Auto::default(),
        updated_at: Auto::default(),
    };
    p.insert(pool).await.unwrap();
    assert_eq!(list_enabled(pool, "/login").await.len(), 1);
    let p = resolve_by_slug(pool, "old", "https://x/cb".into())
        .await
        .unwrap()
        .unwrap();
    assert!(!p.allow_email_link, "an unreadable flag is off");
    assert_eq!(p.sso.client_secret, "s3cret");
    // `check --deploy` reads the missing flag as off too, and names the provider.
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    user(pool, &format!("old{n}"), &format!("old{n}@example.com")).await;
    assert_eq!(tenant_stranded(pool).await, ["old"]);
    let key = p.key(LinkSource::Tenant);
    create_link(pool, &key, "sub-old", 9).await.unwrap();
    let ok = One(Some(Account::new(9, false, true)));
    assert_eq!(
        sign_in(pool, &key, true, &profile("sub-old", "x@example.com"), &ok)
            .await
            .unwrap(),
        9
    );
    // The legacy shape must not outlive the test in the shared database.
    rustango::testkit::matrix::fresh_table::<SsoProvider>(pool).await;
}

/// A database without the provider table holds no providers, at sign-in and in
/// `check --deploy` alike, so a tenant falls through to the shared set (#2366).
async fn a_missing_provider_table_holds_no_providers(pool: &Pool) {
    rustango::testkit::matrix::drop_table(pool, "rustango_sso_providers").await;
    let found = resolve_by_slug(pool, "corp", "https://x/cb".into()).await;
    assert!(matches!(found, Ok(None)), "{found:?}");
    assert!(list_enabled(pool, "/login").await.is_empty());
    assert!(tenant_stranded(pool).await.is_empty());
    rustango::testkit::matrix::fresh_table::<SsoProvider>(pool).await;
}

/// The `check --deploy` scan: linking off, no link rows, existing users (#2359).
async fn check_finds_providers_that_refuse_every_user(pool: &Pool) {
    use rustango::sql::FetcherPool as _;
    // Unique per run: the shared user tables keep earlier runs' rows.
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    user(pool, &format!("chk{n}"), &format!("chk{n}@example.com")).await;
    provider(pool, "corp", false).await;
    provider(pool, "open", true).await;
    provider(pool, "off", false).await;
    let mut off = SsoProvider::objects()
        .filter("slug", "off")
        .fetch(pool)
        .await
        .unwrap()
        .remove(0);
    off.enabled = false;
    off.save(pool).await.unwrap();
    let corp = resolve_by_slug(pool, "corp", String::new())
        .await
        .unwrap()
        .unwrap();
    // A link of another source is not this provider's link.
    create_link(pool, &corp.key(LinkSource::Shared), "sub-1", 1)
        .await
        .unwrap();
    assert_eq!(tenant_stranded(pool).await, ["corp"]);
    create_link(pool, &corp.key(LinkSource::Tenant), "sub-1", 1)
        .await
        .unwrap();
    assert!(tenant_stranded(pool).await.is_empty());

    #[cfg(feature = "admin-sso")]
    {
        use rustango::testkit::sso_check as check;
        // The admin never links by email, so `open` counts too.
        let mut root = rustango::admin::AdminUser::new_with_password(
            &format!("chk{n}"),
            &secrets::password("pw-123456789"),
            true,
        )
        .unwrap();
        root.insert(pool).await.unwrap();
        let mut got = check::admin_providers(pool).await.unwrap();
        got.sort();
        assert_eq!(got, ["corp", "open"]);
        let open = resolve_by_slug(pool, "open", String::new())
            .await
            .unwrap()
            .unwrap();
        create_link(pool, &open.key(LinkSource::Admin), "sub-1", 1)
            .await
            .unwrap();
        assert_eq!(check::admin_providers(pool).await.unwrap(), ["corp"]);

        use check::SharedSsoProvider;
        rustango::testkit::matrix::fresh_table::<SharedSsoProvider>(pool).await;
        for (slug, allow) in [
            ("team", false),
            ("corp", false),
            ("free", true),
            ("off", false),
        ] {
            let mut p = SharedSsoProvider::new(slug, "oidc", "cid", "s3cret");
            // Not the tenant rows' issuer, so their shared-source link above is no match.
            p.issuer_url = Some("https://shared.example".into());
            p.allow_email_link = allow;
            p.insert(pool).await.unwrap();
        }
        // `corp` is the tenant's own enabled row, so the shared one is never
        // used here; the tenant's `off` row is disabled, so the shared one is.
        assert_eq!(shared_stranded(pool, pool).await, ["off", "team"]);
        let team = SharedSsoProvider::objects()
            .filter("slug", "team")
            .fetch(pool)
            .await
            .unwrap()
            .remove(0);
        let link = |issuer: &str| SsoLink {
            id: Auto::default(),
            provider_source: "shared".into(),
            provider_id: team.id.get().copied().unwrap(),
            issuer: issuer.into(),
            subject: "sub-1".into(),
            key_sha256: rustango::auth::sso::link::key_sha256(issuer, "sub-1"),
            user_id: 1,
            created_at: Auto::default(),
            provisioned: false,
            last_used_at: None,
        };
        // Sign-in matches the issuer exactly, so a case variant is no link (MySQL `_ci`).
        link("oidc|https://SHARED.example")
            .insert(pool)
            .await
            .unwrap();
        assert_eq!(shared_stranded(pool, pool).await, ["off", "team"]);
        link("oidc|https://shared.example")
            .insert(pool)
            .await
            .unwrap();
        assert_eq!(shared_stranded(pool, pool).await, ["off"]);
        // Other suites on this database recreate it through the migrations.
        rustango::testkit::matrix::drop_table(pool, "rustango_shared_sso_providers").await;
    }
}

/// `check --deploy` names provider settings that weaken sign-in.
async fn check_warns_about_risky_settings(pool: &Pool) {
    use rustango::sql::FetcherPool as _;
    use rustango::testkit::sso_check::{tenant_risks, Risk};
    let edit = |slug: &'static str, f: fn(&mut SsoProvider)| async move {
        let mut p = SsoProvider::objects()
            .filter("slug", slug)
            .fetch(pool)
            .await
            .unwrap()
            .remove(0);
        f(&mut p);
        p.save(pool).await.unwrap();
    };
    for slug in [
        "safe", "linky", "staffy", "plain", "local", "loose", "lax", "preset", "off",
    ] {
        provider(pool, slug, slug == "linky" || slug == "off").await;
    }
    edit("staffy", |p| p.allow_email_link_staff = true).await;
    edit("plain", |p| {
        p.issuer_url = Some("HTTP://idp.example/realm".into())
    })
    .await;
    edit("local", |p| {
        p.issuer_url = Some("http://127.0.0.1:8080".into())
    })
    .await;
    // Multi-tenant Microsoft: claims are read only under a tid pin.
    edit("loose", |p| {
        p.kind = "microsoft".into();
        p.issuer_url = None;
        p.role_map = serde_json::json!({"Admin": "Editor"});
    })
    .await;
    edit("lax", |p| {
        p.kind = "microsoft".into();
        p.issuer_url = None;
        p.role_map = serde_json::json!({"Admin": "Editor"});
        p.allowed_idp_tenants = Some("t1".into());
    })
    .await;
    edit("safe", |p| {
        p.issuer_url = Some("https://login.microsoftonline.com/organizations/v2.0".into());
        p.required_claims = serde_json::json!({"roles": ["Member"]});
    })
    .await;
    edit("preset", |p| {
        p.kind = "google".into();
        p.issuer_url = None;
        p.allow_email_link = true;
    })
    .await;
    edit("off", |p| p.enabled = false).await;
    let risks = |found: Vec<rustango::testkit::sso_check::Risky>| {
        let mut got: Vec<(String, Risk)> = found.into_iter().map(|r| (r.slug, r.why)).collect();
        got.sort();
        got
    };
    let want = |rows: &[(&str, Risk)]| -> Vec<(String, Risk)> {
        rows.iter().map(|(s, r)| ((*s).to_owned(), *r)).collect()
    };
    assert_eq!(
        risks(tenant_risks(pool).await.unwrap()),
        want(&[
            ("linky", Risk::EmailLinkOnCustomIdp),
            ("loose", Risk::UnpinnedDirectoryClaims),
            ("plain", Risk::InsecureIssuer),
            ("safe", Risk::UnpinnedDirectoryClaims),
            ("staffy", Risk::EmailLinkOnCustomIdp),
        ])
    );

    #[cfg(feature = "admin-sso")]
    {
        use rustango::testkit::sso_check::{admin_risks, shared_risks, SharedSsoProvider};
        // The admin never links by email.
        assert_eq!(
            risks(admin_risks(pool).await.unwrap()),
            want(&[
                ("loose", Risk::UnpinnedDirectoryClaims),
                ("plain", Risk::InsecureIssuer),
                ("safe", Risk::UnpinnedDirectoryClaims),
            ])
        );
        rustango::testkit::matrix::fresh_table::<SharedSsoProvider>(pool).await;
        for (slug, signup) in [
            ("open", Some("open")),
            ("listed", Some("allowlist")),
            ("invited", Some("invite_only")),
            ("closed", None),
        ] {
            let mut p = SharedSsoProvider::new(slug, "oidc", "cid", "s3cret");
            p.issuer_url = Some("https://shared.example".into());
            p.allow_email_link = slug == "closed";
            p.allowed_email_domains = Some("example.com".into());
            p.signup_mode = signup.map(str::to_owned);
            p.insert(pool).await.unwrap();
        }
        assert_eq!(
            risks(shared_risks(pool).await.unwrap()),
            want(&[
                ("closed", Risk::EmailLinkOnCustomIdp),
                ("listed", Risk::SharedSignup),
                ("open", Risk::SharedSignup),
            ])
        );
        // Other suites on this database recreate it through the migrations.
        rustango::testkit::matrix::drop_table(pool, "rustango_shared_sso_providers").await;
    }
}

/// Sign-in finds a link by subject through an index, not a scan of every
/// link of the provider.
async fn subject_lookup_has_an_index(pool: &Pool) {
    use rustango::core::SqlValue;
    const NAME: &str = "rustango_sso_links_provider_source_provider_id_subject_idx";
    let sql = match pool.dialect().kind() {
        rustango::sql::DialectKind::Postgres => {
            "SELECT indexdef FROM pg_indexes WHERE indexname = $1"
        }
        rustango::sql::DialectKind::Mysql => {
            "SELECT CAST(GROUP_CONCAT(column_name ORDER BY seq_in_index) AS CHAR) \
             FROM information_schema.statistics \
             WHERE table_schema = DATABASE() AND index_name = ?"
        }
        rustango::sql::DialectKind::Sqlite => {
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?"
        }
        _ => unreachable!("unhandled variant"),
    };
    let rows: Vec<(Option<String>,)> =
        rustango::sql::raw_query_pool(sql, vec![SqlValue::String(NAME.into())], pool)
            .await
            .expect("read the index");
    let def = rows
        .into_iter()
        .next()
        .and_then(|r| r.0)
        .unwrap_or_default();
    let at: Vec<Option<usize>> = ["provider_source", "provider_id", "subject"]
        .iter()
        .map(|c| def.find(c))
        .collect();
    assert!(
        at.iter().all(Option::is_some) && at.windows(2).all(|w| w[0] < w[1]),
        "no (provider_source, provider_id, subject) index: {def:?}"
    );
    if pool.dialect().kind() == rustango::sql::DialectKind::Sqlite {
        let query = SsoLink::objects()
            .filter("provider_source", "admin")
            .filter("provider_id", 1_i64)
            .filter("subject", "sub-1".to_owned())
            .compile()
            .expect("compile");
        let plan = rustango::sql::explain_pool(&query, Default::default(), pool)
            .await
            .expect("explain");
        assert!(plan.contains("subject=?"), "{plan}");
    }
}

tri_dialect_test!(
    setup: setup,
    scenarios: [
        subject_lookup_has_an_index,
        key_matches_every_part,
        subject_match_is_exact,
        email_match_is_exact,
        a_failing_user_lookup_keeps_the_link,
        issuer_case_is_part_of_the_key,
        a_hand_made_link_gets_its_key,
        a_concurrent_first_login_reuses_the_link,
        sign_in_rules,
        a_link_to_a_deleted_user_is_dropped,
        a_link_older_than_its_account,
        editing_created_at_keeps_the_link,
        a_reused_id_drops_the_link,
        loaddata_keeps_a_user_and_its_link,
        loaddata_of_an_older_dump_keeps_the_link,
        check_counts_links_older_than_their_user,
        the_db_default_joined_at_is_utc,
        provider_changes_drop_links,
        resolve_reads_row_secret_and_flag,
        a_table_without_the_flag_still_serves_logins,
        a_missing_provider_table_holds_no_providers,
        check_finds_providers_that_refuse_every_user,
        check_warns_about_risky_settings,
    ],
);
