//! The commands `setup` and `traffic`.

use std::path::Path;
use std::time::Duration;

use rand::seq::IndexedRandom as _;
use rand::Rng as _;
use rustango::http::http_client::HttpClient;
use rustango::manage::{ArgSpec, CommandContext};
use rustango::prelude::*;
use rustango::sql::{sqlx, ExecError, ForeignKey, Pool};
use rustango::tenancy::manage::api::{create_tenant_if_missing, CreateTenantOpts};

use crate::models::{Article, Author, Comment};

type CommandError = Box<dyn std::error::Error + Send + Sync>;

const TENANTS: [&str; 2] = ["acme", "globex"];
const AUTHORS: [&str; 5] = ["Ada", "Ben", "Chloe", "Dmitri", "Esra"];
/// So many that reading all of them, as `/report` does, is slow.
const ARTICLES: usize = 15_000;

/// Makes what is missing, so it is safe to run again.
pub async fn setup(ctx: CommandContext, _args: Vec<String>) -> Result<(), CommandError> {
    let handle = ctx.tenant_pools().ok_or("this command needs tenants")?;
    let pools = handle
        .typed::<sqlx::Postgres>()
        .ok_or("this demo runs on PostgreSQL")?;
    let url = rustango::env::database_url_from_env()?;
    for slug in TENANTS {
        let migrations = Path::new("migrations");
        create_tenant_if_missing(&pools, &url, migrations, slug, CreateTenantOpts::default())
            .await?;
    }
    let sweep = handle
        .for_each_tenant(|_org, pool| async move { fill(&pool).await })
        .await?;
    if let Some((slug, e)) = sweep.errors().next() {
        return Err(format!("{slug}: {e}").into());
    }
    Ok(())
}

async fn fill(pool: &Pool) -> Result<(), ExecError> {
    if Article::objects().count(pool).await? > 0 {
        return Ok(());
    }
    let mut authors: Vec<_> = AUTHORS
        .iter()
        .map(|name| Author {
            id: Auto::Unset,
            name: (*name).into(),
        })
        .collect();
    Author::bulk_insert(&mut authors, pool).await?;
    let body = "A river of small news runs past the old town every morning. ".repeat(40);
    let mut articles: Vec<_> = (1..=ARTICLES)
        .zip(authors.iter().cycle())
        .map(|(n, author)| Article {
            id: Auto::Unset,
            slug: format!("news-{n}"),
            title: format!("News number {n}"),
            body: body.clone(),
            author: ForeignKey::new(key(&author.id)),
        })
        .collect();
    for part in articles.chunks_mut(200) {
        Article::bulk_insert(part, pool).await?;
    }
    let mut comments: Vec<_> = articles[..100]
        .iter()
        .flat_map(|a| (1..=5).map(move |n| (a, n)))
        .map(|(a, n)| Comment {
            id: Auto::Unset,
            article: ForeignKey::new(key(&a.id)),
            text: format!("Comment {n}: I read this twice."),
        })
        .collect();
    Comment::bulk_insert(&mut comments, pool).await
}

fn key(id: &Auto<i64>) -> i64 {
    *id.get().expect("a saved row has its id")
}

/// The path, and how often it is asked for compared with the others.
const VISITS: [(&str, u32); 8] = [
    ("/articles/{id}", 50),
    ("/", 14),
    ("/price/{id}", 14),
    ("/n-plus-one", 6),
    ("/one-query", 6),
    ("/newsletter", 4),
    ("/report", 3),
    ("/broken", 3),
];

/// Behaves like visitors, so the graphs are not empty. Runs until it is stopped.
pub async fn traffic(_ctx: CommandContext, args: Vec<String>) -> Result<(), CommandError> {
    let args = ArgSpec::new("traffic [--url <address>] [--per-second <n>]")
        .option("--url")
        .option("--per-second")
        .parse(&args)?;
    let url = args
        .value("--url")?
        .unwrap_or("http://127.0.0.1:8080")
        .to_owned();
    let per_second: u32 = args.value("--per-second")?.unwrap_or("3").parse()?;
    if !(1..=50).contains(&per_second) {
        return Err("--per-second must be from 1 to 50".into());
    }
    let client = HttpClient::builder().max_retries(0).build()?;
    let mut tick = tokio::time::interval(Duration::from_secs(1) / per_second);
    let mut stop = std::pin::pin!(rustango::server::shutdown::shutdown_signal());
    tracing::info!(%url, per_second, "visiting the pages");
    loop {
        tokio::select! {
            () = &mut stop => return Ok(()),
            _ = tick.tick() => {}
        }
        let (client, url) = (client.clone(), url.clone());
        tokio::spawn(async move {
            if let Err(e) = visit(&client, &url).await {
                tracing::warn!(error = %e, "a visit did not work");
            }
        });
    }
}

async fn visit(client: &HttpClient, url: &str) -> Result<(), CommandError> {
    let (tenant, path) = {
        let mut rng = rand::rng();
        // `acme` is the busy one.
        let tenant = TENANTS[usize::from(rng.random_bool(0.3))];
        let (path, _) = VISITS.choose_weighted(&mut rng, |(_, weight)| *weight)?;
        let id = rng.random_range(1..=100).to_string();
        (tenant, path.replace("{id}", &id))
    };
    let address = format!("{url}{path}");
    let request = if path == "/newsletter" {
        client.post(address)
    } else {
        client.get(address)
    };
    request
        .header("host", format!("{tenant}.localhost"))?
        .send()
        .await?;
    Ok(())
}
