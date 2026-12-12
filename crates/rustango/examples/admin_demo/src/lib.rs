//! Models for the admin guide (docs/admin.md). The `admin(...)` block on
//! `Post` exercises the configurable surface of the auto-admin; `Comment` is
//! shown as an inline on the post edit page.

use chrono::{DateTime, TimeZone, Utc};
use rustango::sql::{CounterPool as _, Pool};
use rustango::{Auto, Model};

#[derive(Model, Clone, Debug)]
#[rustango(table = "authors", display = "name")]
pub struct Author {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 120)]
    pub name: String,
    #[rustango(max_length = 200)]
    pub email: String,
}

#[derive(Model, Clone, Debug)]
#[rustango(table = "tags", display = "name")]
pub struct Tag {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 60)]
    pub name: String,
    #[rustango(max_length = 60)]
    pub slug: String,
}

/// The showcase model. Almost every `admin(...)` knob is set here so the
/// generated list + edit pages demonstrate the feature set.
#[derive(Model, Clone, Debug)]
#[rustango(
    table = "posts",
    display = "title",
    admin(
        list_display = "id, title, author_id, status, view_count, published_at",
        list_display_links = "id, title",
        list_filter = "status, author_id",
        search_fields = "title, body",
        search_help_text = "Search posts by title or body",
        ordering = "-published_at",
        list_per_page = 10,
        date_hierarchy = "published_at",
        fieldsets = "Content: title, slug, body, status | Publishing: author_id, published_at, view_count",
        actions = "publish, archive",
    ),
    audit(track = "title, body, status")
)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
    #[rustango(max_length = 200)]
    pub slug: String,
    pub body: String,
    #[rustango(max_length = 20, default = "'draft'")]
    pub status: String, // draft | published | archived
    pub author_id: i64,
    pub view_count: i64,
    pub published_at: DateTime<Utc>,
}

#[derive(Model, Clone, Debug)]
#[rustango(
    table = "comments",
    display = "author_name",
    admin(list_display = "id, post_id, author_name, created_at")
)]
pub struct Comment {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub post_id: i64,
    #[rustango(max_length = 120)]
    pub author_name: String,
    pub body: String,
    pub created_at: DateTime<Utc>,
}

// Show each post's comments as a read-only inline table on the post edit page.
rustango::register_admin_inline!(
    parent = "posts",
    child = "comments",
    fk = "post_id",
    kind = rustango::admin::inlines::InlineKind::Tabular,
    label = "Comments",
    fields = &["author_name", "body", "created_at"],
);

/// Idempotent demo seed: 3 authors, 5 tags, 15 posts (varied status + dates)
/// and comments, so the admin has browsable content. Shared by the binary's
/// boot-time `.seed()` hook and the integration test.
pub async fn seed(pool: &Pool) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if Post::objects().count(pool).await? > 0 {
        return Ok(());
    }

    let mut author_ids = Vec::new();
    for name in ["Ada Lovelace", "Alan Turing", "Grace Hopper"] {
        let mut a = Author {
            id: Auto::default(),
            name: name.into(),
            email: format!(
                "{}@example.com",
                name.split(' ').next().unwrap().to_lowercase()
            ),
        };
        a.save(pool).await?;
        author_ids.push(a.id.get().copied().unwrap());
    }

    for t in ["rust", "web", "orm", "admin", "async"] {
        let mut tag = Tag {
            id: Auto::default(),
            name: t.into(),
            slug: t.into(),
        };
        tag.save(pool).await?;
    }

    let statuses = ["draft", "published", "archived"];
    for i in 1..=15i64 {
        let month = (((i - 1) % 6) + 1) as u32;
        let day = ((i % 27) + 1) as u32;
        let mut p = Post {
            id: Auto::default(),
            title: format!("Post {i}: exploring rustango"),
            slug: format!("post-{i}"),
            body: format!(
                "This is the body of post {i}. It exists to fill the admin with browsable content."
            ),
            status: statuses[(i as usize) % 3].into(),
            author_id: author_ids[(i as usize) % author_ids.len()],
            view_count: (i * 37) % 500,
            published_at: Utc.with_ymd_and_hms(2025, month, day, 12, 0, 0).unwrap(),
        };
        p.save(pool).await?;
        let pid = p.id.get().copied().unwrap();

        for c in 1..=3u32 {
            let mut cm = Comment {
                id: Auto::default(),
                post_id: pid,
                author_name: format!("Commenter {c}"),
                body: format!("Comment {c} on post {i}."),
                created_at: Utc.with_ymd_and_hms(2025, month, day, 13, c, 0).unwrap(),
            };
            cm.save(pool).await?;
        }
    }
    Ok(())
}

/// The admin the server mounts at `/admin`: behind a login, with the two
/// bulk actions. Create the first account with `cargo run -- create-admin <name>`.
///
/// # Errors
/// On the prod tier without a valid `RUSTANGO_SESSION_SECRET`.
pub fn admin_router(
    pool: Pool,
) -> Result<axum::Router, rustango::auth::signed_cookie::SessionSecretError> {
    use rustango::admin::ActionPerm;
    use rustango::auth::signed_cookie::{tier_from_env, try_load_session_secret_for_tier};
    let secret = try_load_session_secret_for_tier(
        &tier_from_env(),
        std::path::Path::new("./var/.rustango_session.key"),
    )?;
    Ok(rustango::admin::Builder::new(pool)
        .title("Admin Demo")
        .subtitle("rustango auto-admin showcase")
        .admin_prefix("/admin")
        .with_session_auth(secret)
        .register_action("posts", "publish", ActionPerm::Change, |ctx| {
            Box::pin(async move { set_status(ctx, "published").await })
        })
        .register_action("posts", "archive", ActionPerm::Change, |ctx| {
            Box::pin(async move { set_status(ctx, "archived").await })
        })
        .build())
}

/// Bulk action handler — sets `status` on every selected post the user
/// may change, in the admin's transaction so its audit rows commit with it.
async fn set_status(
    mut ctx: rustango::admin::ActionCtx<'_>,
    status: &str,
) -> Result<(), rustango::admin::AdminError> {
    use rustango::admin::AdminError;
    let pks = ctx.pks();
    if !pks.is_empty() {
        let query = Post::objects()
            .filter("id__in", rustango::core::SqlValue::List(pks.to_vec()))
            .update()
            .set("status", status)
            .compile()
            .map_err(|e| AdminError::Internal(e.to_string()))?;
        rustango::sql::update_tx(&query, ctx.tx()).await?;
    }
    Ok(())
}
