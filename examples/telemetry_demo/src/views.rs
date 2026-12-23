//! The pages.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::Extension;
use rustango::http::http_client::HttpClient;
use rustango::jobs::{JobSink as _, TenantJobs};
use rustango::prelude::*;
use rustango::sql::{ExecError, ForeignKey, Pool};
use rustango::templates::extensions::html_tera_from_glob;
use rustango::templates::tera::{Context, Tera};
use rustango::tenancy::extractors::TenantScope;
use tracing::Instrument as _;

use crate::jobs::SendNewsletter;
use crate::models::{Article, Author, Comment};
use crate::prices::Price;

/// What the pages share.
#[derive(Clone)]
pub struct Site {
    templates: Arc<Tera>,
    http: HttpClient,
    prices_url: String,
}

impl Site {
    /// # Errors
    /// A template that does not load, or an HTTP client that cannot be built.
    pub fn new() -> Result<Self, Box<dyn std::error::Error>> {
        Ok(Self {
            templates: Arc::new(html_tera_from_glob("templates/**/*.html")?),
            http: HttpClient::builder()
                .timeout(Duration::from_secs(5))
                .build()?,
            prices_url: std::env::var("PRICES_URL")
                .unwrap_or_else(|_| "http://127.0.0.1:8081".into()),
        })
    }

    fn page(&self, template: &str, t: &TenantScope, mut cx: Context) -> Page {
        cx.insert("tenant", &t.org.slug);
        Ok(Html(self.templates.render(template, &cx)?).into_response())
    }
}

/// Any error becomes a 500. Its text goes to the log, not to the visitor.
pub struct Failed(String);

impl<E: std::fmt::Display> From<E> for Failed {
    fn from(e: E) -> Self {
        Self(e.to_string())
    }
}

impl IntoResponse for Failed {
    fn into_response(self) -> Response {
        tracing::error!(error = %self.0, "the page failed");
        StatusCode::INTERNAL_SERVER_ERROR.into_response()
    }
}

type Page = Result<Response, Failed>;

pub async fn start(State(site): State<Site>, t: TenantScope) -> Page {
    site.page("start.html", &t, Context::new())
}

/// The normal page: a few short steps, one after the other.
pub async fn article(State(site): State<Site>, t: TenantScope, Path(id): Path<i64>) -> Page {
    let found = load_article(id, t.pool())
        .instrument(tracing::info_span!("load_article"))
        .await?;
    let Some(article) = found else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let comments = load_comments(id, t.pool())
        .instrument(tracing::info_span!("load_comments"))
        .await?;
    let newest = load_newest(t.pool())
        .instrument(tracing::info_span!("load_newest"))
        .await?;

    let mut cx = Context::new();
    cx.insert("title", &article.title);
    cx.insert("body", &article.body);
    cx.insert("author", &author_of(&article));
    let comments: Vec<_> = comments.into_iter().map(|c| c.text).collect();
    cx.insert("comments", &comments);
    let newest: Vec<_> = newest.into_iter().map(|a| a.title).collect();
    cx.insert("newest", &newest);
    site.page("article.html", &t, cx)
}

async fn load_article(id: i64, pool: &Pool) -> Result<Option<Article>, ExecError> {
    Article::objects()
        .where_(Article::id.eq(id))
        .select_related(Article::author)
        .first(pool)
        .await
}

async fn load_comments(article: i64, pool: &Pool) -> Result<Vec<Comment>, ExecError> {
    Comment::objects()
        .where_(Comment::article.eq(article))
        .order_by(Comment::id.asc())
        .limit(20)
        .fetch(pool)
        .await
}

async fn load_newest(pool: &Pool) -> Result<Vec<Article>, ExecError> {
    Article::objects()
        .order_by(Article::id.desc())
        .limit(5)
        .fetch(pool)
        .await
}

fn author_of(article: &Article) -> String {
    article
        .author
        .value()
        .map(|a| a.name.clone())
        .unwrap_or_default()
}

const LISTED: i64 = 50;

/// The mistake: one query for the list, then one more for each row.
pub async fn n_plus_one(State(site): State<Site>, t: TenantScope) -> Page {
    let started = Instant::now();
    let articles = Article::objects()
        .order_by(Article::id.asc())
        .limit(LISTED)
        .fetch(t.pool())
        .instrument(tracing::info_span!("load_list"))
        .await?;
    let mut rows = Vec::new();
    for article in articles {
        let author = Author::objects()
            .where_(Author::id.eq(*article.author.key()))
            .first(t.pool())
            .instrument(tracing::info_span!("load_author"))
            .await?;
        rows.push((article.title, author.map(|a| a.name).unwrap_or_default()));
    }
    list(&site, &t, &rows, 1 + rows.len(), started)
}

/// The same page done right: the authors come with the list.
pub async fn one_query(State(site): State<Site>, t: TenantScope) -> Page {
    let started = Instant::now();
    let articles = Article::objects()
        .order_by(Article::id.asc())
        .select_related(Article::author)
        .limit(LISTED)
        .fetch(t.pool())
        .instrument(tracing::info_span!("load_list"))
        .await?;
    let rows: Vec<_> = articles
        .iter()
        .map(|a| (a.title.clone(), author_of(a)))
        .collect();
    list(&site, &t, &rows, 1, started)
}

fn list(
    site: &Site,
    t: &TenantScope,
    rows: &[(String, String)],
    queries: usize,
    started: Instant,
) -> Page {
    let mut cx = Context::new();
    cx.insert("rows", rows);
    cx.insert("queries", &queries);
    cx.insert("millis", &started.elapsed().as_millis());
    site.page("list.html", t, cx)
}

/// The slow page: it reads every article to count the words.
pub async fn report(State(site): State<Site>, t: TenantScope) -> Page {
    let articles = Article::objects()
        .fetch(t.pool())
        .instrument(tracing::info_span!("load_every_article"))
        .await?;
    let words: usize =
        tracing::info_span!("count_words", articles = articles.len()).in_scope(|| {
            articles
                .iter()
                .map(|a| a.body.split_whitespace().count())
                .sum()
        });
    let mut cx = Context::new();
    cx.insert("articles", &articles.len());
    cx.insert("words", &words);
    site.page("report.html", &t, cx)
}

/// The broken page: it saves an article with a slug that is taken.
pub async fn broken(t: TenantScope) -> Page {
    let first = Article::objects()
        .order_by(Article::id.asc())
        .first(t.pool())
        .await?
        .ok_or("no articles; run the command `setup`")?;
    let mut copy = Article {
        id: Auto::Unset,
        slug: first.slug,
        title: "A copy".into(),
        body: String::new(),
        author: ForeignKey::new(*first.author.key()),
    };
    let save = async {
        let saved = copy.insert(t.pool()).await;
        if let Err(e) = &saved {
            // Marks the query, with the database's code and without its text.
            rustango_telemetry::record_db_error(e);
        }
        saved
    };
    save.instrument(tracing::info_span!("save_article")).await?;
    Ok("saved, and that is wrong".into_response())
}

/// Asks the second service, and hands it the trace.
pub async fn price(State(site): State<Site>, t: TenantScope, Path(id): Path<i64>) -> Page {
    let price = ask_price(&site, id)
        .instrument(tracing::info_span!("ask_price_service"))
        .await?;
    let mut cx = Context::new();
    cx.insert("article", &price.article);
    cx.insert(
        "price",
        &format!("{}.{:02}", price.cents / 100, price.cents % 100),
    );
    site.page("price.html", &t, cx)
}

async fn ask_price(site: &Site, article: i64) -> Result<Price, Failed> {
    let mut headers = HeaderMap::new();
    rustango_telemetry::inject(&mut headers);
    let mut request = site
        .http
        .get(format!("{}/prices/{article}", site.prices_url));
    if let Some(trace) = headers.get("traceparent") {
        request = request.header("traceparent", trace.to_str()?)?;
    }
    let answer = request.send().await?;
    if !answer.status().is_success() {
        return Err(format!("the price service answered {}", answer.status()).into());
    }
    Ok(answer.json().await?)
}

pub async fn newsletter(State(site): State<Site>, t: TenantScope) -> Page {
    let mut cx = Context::new();
    cx.insert("queued", &false);
    site.page("newsletter.html", &t, cx)
}

/// Answers at once; a worker does the work later. Nobody signs in here, so
/// there is no CSRF token. An app with users needs one.
pub async fn send_newsletter(
    State(site): State<Site>,
    t: TenantScope,
    Extension(jobs): Extension<TenantJobs>,
) -> Page {
    jobs.on(&t)
        .dispatch(&SendNewsletter { article: 1 })
        .instrument(tracing::info_span!("queue_newsletter"))
        .await?;
    let mut cx = Context::new();
    cx.insert("queued", &true);
    site.page("newsletter.html", &t, cx)
}
