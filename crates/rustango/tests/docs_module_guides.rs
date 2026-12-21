//! The short module examples in the guides compile and do what they say:
//! html-views, caching, logging, email, jobs, testing and viewsets.

#![cfg(all(
    feature = "sqlite",
    feature = "cache",
    feature = "notifications",
    feature = "template_views",
    feature = "tenancy"
))]

use std::sync::Arc;

use rustango::prelude::*;
use rustango::sql::Pool;

#[derive(Model, Clone, Debug)]
#[rustango(table = "docs_guides_post")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 100)]
    pub title: String,
}

#[tokio::test]
async fn flash_message_and_csv() {
    use rustango::http::csv_response::CsvResponse;
    use rustango::http::messages;
    use rustango::text::csv::csv_from_json_rows;
    use serde_json::json;

    let headers = axum::http::HeaderMap::new();
    let res = messages::redirect_with_success(b"a secret", &headers, "Saved.", "/items");
    assert!(res.status().is_redirection());
    assert_eq!(res.headers()["location"], "/items");

    let rows = vec![
        json!({"id": 1, "name": "Alice"}),
        json!({"id": 2, "name": "Bob, Jr."}),
    ];
    let csv = csv_from_json_rows(&["id", "name"], &rows);
    assert!(csv.as_str().contains("\"Bob, Jr.\""), "{}", csv.as_str());
    let res =
        axum::response::IntoResponse::into_response(CsvResponse::new(csv).filename("users.csv"));
    let name = res.headers()["content-disposition"].to_str().unwrap();
    assert!(name.contains("users.csv"), "{name}");
}

#[test]
fn sitemap_and_feed() {
    use rustango::templates::sitemaps::{render_sitemap, ChangeFreq, SitemapEntry};
    use rustango::templates::syndication::{render_rss, Feed, FeedItem};

    let sitemap = render_sitemap(&vec![SitemapEntry::new(
        "https://example.com/articles/hello",
    )
    .with_changefreq(ChangeFreq::Weekly)
    .with_priority(0.8)]);
    assert!(sitemap.contains("<changefreq>weekly</changefreq>"));

    let feed = Feed {
        title: "Example blog".into(),
        link: "https://example.com/".into(),
        description: "Latest articles.".into(),
        language: Some("en".into()),
        last_build_date: None,
        items: vec![FeedItem::new("Hello", "https://example.com/articles/hello")],
    };
    assert!(render_rss(&feed).contains("<title>Hello</title>"));
}

#[tokio::test]
async fn flat_pages_and_redirects() {
    use axum::{middleware::from_fn_with_state, Router};
    use rustango::http::redirects::{redirects_middleware, RedirectMap};
    use rustango::templates::flatpages::{flatpages_middleware, FlatPage, FlatPageMap};
    use tower::ServiceExt as _;

    let pages =
        Arc::new(FlatPageMap::new().add("/about", FlatPage::new("About", "<h1>About us</h1>")));
    let moved = Arc::new(RedirectMap::new().add_permanent("/old-blog", "/blog"));
    let app: Router = Router::new()
        .layer(from_fn_with_state(pages, flatpages_middleware))
        .layer(from_fn_with_state(moved, redirects_middleware));

    let get = |path: &str| {
        let req = axum::http::Request::get(path)
            .body(axum::body::Body::empty())
            .unwrap();
        app.clone().oneshot(req)
    };
    assert_eq!(get("/about").await.unwrap().status(), 200);
    let res = get("/old-blog").await.unwrap();
    assert!(res.status().is_redirection());
    assert_eq!(res.headers()["location"], "/blog");
}

#[tokio::test]
async fn feature_flags() -> Result<(), Box<dyn std::error::Error>> {
    use rustango::cache::feature_flags::FeatureFlags;
    use rustango::cache::{BoxedCache, InMemoryCache};

    let cache: BoxedCache = Arc::new(InMemoryCache::new());
    let flags = FeatureFlags::new(cache);
    flags.enable_for_user("new_checkout", "u-42").await?;
    flags.set_percentage("new_checkout", 25).await?;
    assert!(flags.is_enabled_for("new_checkout", "u-42").await);
    let mut on = 0;
    for n in 0..400 {
        on += usize::from(
            flags
                .is_enabled_for("new_checkout", &format!("p-{n}"))
                .await,
        );
    }
    assert!((40..=160).contains(&on), "about a quarter of 400, got {on}");
    Ok(())
}

#[tokio::test]
async fn metrics_for_prometheus() {
    use rustango::auth::access::RouteAccess;
    use rustango::metrics::{metrics_router, MetricsRegistry};
    use tower::ServiceExt as _;

    let reg = MetricsRegistry::new();
    let app: axum::Router =
        axum::Router::new().merge(metrics_router(reg.clone(), RouteAccess::allow_anonymous()));
    reg.counter(
        "http_requests_total",
        &[("path", "/api/posts"), ("status", "200")],
    )
    .inc();
    reg.histogram("http_request_duration_seconds", &[("path", "/api/posts")])
        .observe(0.024);
    let depth = reg.gauge("queue_depth", &[("queue", "mail")]);
    depth.set(12.0);
    let open = reg.gauge("uploads_open", &[]);
    open.inc();
    open.dec();

    let req = axum::http::Request::get("/metrics")
        .body(axum::body::Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), 200);
    let body = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(text.contains("http_requests_total"), "{text}");
    let gauges = "# TYPE queue_depth gauge\nqueue_depth{queue=\"mail\"} 12\n\
                  # TYPE uploads_open gauge\nuploads_open 0\n";
    assert!(text.contains(gauges), "{text}");
}

#[tokio::test]
async fn one_notification_on_several_channels() {
    use rustango::email::{BoxedMailer, Email, InMemoryMailer};
    use rustango::notifications::{
        notify, ChannelOutcome, Notifiable, Notification, NotificationContext, NotificationDispatch,
    };

    struct User {
        id: i64,
        email: String,
    }
    struct Welcome {
        name: String,
    }
    impl Notification<User> for Welcome {
        fn build(&self, user: &User) -> NotificationDispatch {
            NotificationDispatch {
                email: Some(
                    Email::new()
                        .to(&user.email)
                        .from("app@example.com")
                        .subject("Welcome!")
                        .body("Thanks for signing up."),
                ),
                database: Some(serde_json::json!({ "type": "user.welcome", "name": self.name })),
                log: Some(format!("welcomed {}", user.email)),
                broadcast: None,
            }
        }
    }
    impl Notifiable for User {
        fn notification_id(&self) -> Option<i64> {
            Some(self.id)
        }
    }

    let outbox = Arc::new(InMemoryMailer::new());
    let mailer: BoxedMailer = outbox.clone();
    let ctx = NotificationContext::new().with_mailer(mailer);
    let user = User {
        id: 7,
        email: "alice@example.com".into(),
    };
    let result = notify(
        &user,
        &Welcome {
            name: "Alice".into(),
        },
        &ctx,
    )
    .await;
    // The payload fills the database channel, but `ctx` has no database.
    assert!(
        matches!(result.database, ChannelOutcome::Failed(_)),
        "{result:?}"
    );
    assert_eq!(result.delivered_count(), 2, "mail and log: {result:?}");
    assert_eq!(outbox.sent().len(), 1);
}

#[tokio::test]
async fn a_spawned_task_keeps_its_audit_source() {
    use rustango::core::task_context::TaskContext;
    use rustango::orm::audit::{current_source, with_source, AuditSource};

    let source = AuditSource::Custom("docs".into());
    let seen = with_source(source, async {
        let ctx = TaskContext::capture();
        tokio::spawn(ctx.install(async move { format!("{:?}", current_source()) }))
            .await
            .unwrap()
    })
    .await;
    assert!(seen.contains("docs"), "{seen}");
}

#[tokio::test]
async fn fixtures_load_parents_first() -> Result<(), Box<dyn std::error::Error>> {
    use rustango::orm::fixtures::{load_all, Fixture};

    let pool = Pool::connect("sqlite::memory:").await?;
    rustango::testkit::create_tables_for::<Post>(&pool).await?;
    let posts = Fixture::new("posts").from_value(serde_json::json!([{"title": "Hello"}]))?;
    let n = load_all(&[("docs_guides_post", &posts)], &pool).await?;
    assert_eq!(n, 1);
    Ok(())
}

#[test]
fn paging_by_hand() {
    use rustango::api::pagination::{LinkHeaderBuilder, PageInfo, Paginator};

    let paginator = Paginator::new(137, 20);
    let page = paginator.get_page(2);
    assert_eq!((page.limit(), page.offset()), (20, 20));
    let link = LinkHeaderBuilder::new("/api/posts")
        .with_page_info(PageInfo::new(2, 7))
        .build();
    let link = format!("{link:?}");
    for rel in ["first", "prev", "next", "last"] {
        assert!(link.contains(rel), "{link}");
    }
}
