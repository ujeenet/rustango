//! Backing test for `docs/why-rustango.md` — the "Ergonomics, side by side"
//! examples. Compiles the model, query, serializer, ViewSet and jobs snippets
//! and checks that each locale carries them verbatim. No DB.
//!
//! Run: `cargo test -p rustango --features sqlite,tenancy,jobs-postgres,scheduler --test why_rustango_doc`

#![allow(dead_code)]

#[path = "support/doc_snippet.rs"]
mod doc_snippet;

/// The snippets below are compiled only with every feature they use; the
/// page check runs on every build and says which part compiled.
#[test]
fn every_locale_carries_the_compiled_snippets() {
    doc_snippet::assert_published(include_str!("why_rustango_doc.rs"), "why-rustango.md");
    let full = cfg!(all(
        feature = "tenancy",
        feature = "jobs-postgres",
        feature = "scheduler",
        feature = "serializer",
        feature = "manage"
    ));
    println!("why-rustango snippets compiled in full: {full}");
}

#[cfg(all(
    feature = "tenancy",
    feature = "jobs-postgres",
    feature = "scheduler",
    feature = "serializer",
    feature = "manage"
))]
mod blog {
    // doc-snippet:start
    use chrono::{DateTime, Utc};
    use rustango::sql::ForeignKey;
    use rustango::{Auto, Model};
    use std::error;

    #[derive(Model, Clone, Debug)]
    #[rustango(table = "authors", display = "name")]
    pub struct Author {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        #[rustango(max_length = 100)]
        pub name: String,
    }

    #[derive(Model, Clone, Debug)]
    #[rustango(
        table = "posts",
        display = "title",
        admin(list_display = "id, title, status", search_fields = "title, body")
    )]
    pub struct Post {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        #[rustango(max_length = 200)]
        pub title: String,
        pub body: String,
        #[rustango(max_length = 20, default = "'draft'")]
        pub status: String,
        pub author: ForeignKey<Author>,
        #[rustango(auto_now_add)]
        pub created_at: Auto<DateTime<Utc>>,
    }
    // doc-snippet:end

    async fn latest(pool: &rustango::sql::Pool) -> Result<(), Box<dyn error::Error>> {
        let pool = pool.clone();
        // doc-snippet:start
        use rustango::prelude::*;

        let posts = Post::objects()
            .where_(Post::status.eq("published"))
            .select_related(Post::author)
            .order_by(Post::created_at.desc())
            .limit(10)
            .fetch(&pool)
            .await?;

        for post in &posts {
            // Loaded by the join above: no extra query per row.
            let author = post.author.value().unwrap();
            println!("{} by {}", post.title, author.name);
        }
        // doc-snippet:end
        Ok(())
    }

    // doc-snippet:start
    use rustango::Serializer;

    #[derive(Serializer, serde::Deserialize, Default)]
    #[serializer(model = Post)]
    pub struct PostSerializer {
        pub id: Auto<i64>,
        #[serializer(validate = "title_min_3")]
        pub title: String,
        pub body: String,
        pub author: ForeignKey<Author>,
    }

    impl PostSerializer {
        fn title_min_3(t: &String) -> Result<(), String> {
            if t.chars().count() < 3 {
                Err("at least 3 characters".into())
            } else {
                Ok(())
            }
        }
    }
    // doc-snippet:end

    fn api() -> axum::Router {
        // doc-snippet:start
        use rustango::api::viewset::ViewSet;
        use rustango::prelude::*;

        let posts_api = ViewSet::for_model(Post::SCHEMA, &["id", "title", "body", "author"])
            .serializer::<PostSerializer>()
            .filter_fields(&["status", "author"])
            .search_fields(&["title", "body"])
            .permissions_for_model::<Post>()
            .strict_bodies(true)
            .tenant_router("/api/posts");
        // doc-snippet:end
        posts_api
    }

    // doc-snippet:start
    use rustango::jobs::{DatabaseJobQueue, Job, JobError, JobRegistry};
    use rustango::scheduler::Scheduler;
    use std::time::Duration;

    #[derive(serde::Serialize, serde::Deserialize)]
    pub struct WelcomeEmail {
        pub to: String,
    }

    impl Job for WelcomeEmail {
        const NAME: &'static str = "welcome_email";

        async fn run(&self) -> Result<(), JobError> {
            tracing::info!(to = %self.to, "sending the welcome email");
            Ok(())
        }
    }
    // doc-snippet:end

    async fn serve() -> Result<(), Box<dyn error::Error>> {
        // doc-snippet:start
        rustango::manage::Cli::new()
            .jobs(|init| async move {
                let queue = DatabaseJobQueue::with_workers(init.pool().clone(), 4);
                queue.register::<WelcomeEmail>().await;
                Ok(queue)
            })
            .scheduler(|_init| {
                let s = Scheduler::new();
                s.every("cleanup", Duration::from_secs(3600), || async { /* ... */ });
                s
            })
            .run()
            .await
        // doc-snippet:end
    }

    async fn dispatch(queue: &DatabaseJobQueue) -> Result<(), Box<dyn error::Error>> {
        use rustango::jobs::JobSink;
        // doc-snippet:start
        let to = "ada@example.com".to_owned();
        queue.dispatch(&WelcomeEmail { to }).await?;
        // doc-snippet:end
        Ok(())
    }
}
