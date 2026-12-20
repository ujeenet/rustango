use axum::response::{IntoResponse, Response};
use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use rustango::admin::{AdminHtml, AdminPage, AdminViewCtx};
use rustango::sql::Pool;

async fn stats(_pool: Pool, req: Request<Body>) -> Response {
    let Some(ctx) = AdminViewCtx::from_extensions(req.extensions()) else {
        return StatusCode::FORBIDDEN.into_response(); // not an admin request
    };
    let mut body = AdminHtml::text("42 posts, 3 drafts");
    if ctx.holds("posts", "publish") {
        body = body
            .push(AdminHtml::trusted(r#"<form method="post" action=""#))
            .push(AdminHtml::text(&ctx.url("/posts/publish-all")))
            .push(AdminHtml::trusted(r#"">"#))
            .push(ctx.csrf_input())
            .push(AdminHtml::trusted(
                "<button>Publish the drafts</button></form>",
            ));
    }
    ctx.render(AdminPage::new("Post statistics", body))
}

rustango::register_admin_view!("posts", "stats", Method::GET, "Statistics", stats);
