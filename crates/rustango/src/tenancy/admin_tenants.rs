//! Tenant pages in the registry admin: create a tenant from its name, run
//! the app's setup again, read its status, and purge it.
//!
//! They go through the same provisioner as the operator console, the CLI
//! and the webhook: the one [`set_admin_provisioner`] installed. The server
//! installs it when tenant provisioning is on. Without one the pages say so
//! and change nothing.
//!
//! | Page | Path | Needs |
//! |---|---|---|
//! | New tenant | `rustango_orgs/provision` | `rustango_orgs.add` |
//! | Tenant actions | `rustango_orgs/{id}/tenant` | `rustango_orgs.view` |
//! | Rerun setup | `POST rustango_orgs/{id}/setup` | `rustango_orgs.change` |
//! | Purge | `POST rustango_orgs/{id}/purge` | `rustango_orgs.delete` |
//!
//! [`set_admin_provisioner`]: super::provision::set_admin_provisioner

use super::first_admin::Handover;
use axum::http::request::Parts;
use std::collections::HashMap;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse as _, Response};

use crate::admin::{AdminCrumb, AdminHtml, AdminPage, AdminViewCtx};
use crate::auth::object_permissions::is_allowed;
use crate::core::tenant::Org;
use crate::core::Column as _;
use crate::http::api_errors::ApiError;
use crate::sql::Pool;

use super::provision::{self, ProvisionRequest, TenantProvisioner};
use super::provision_store as store;
use super::registry_audit::{self, Door};
use super::{form_once, TenancyError};

const TABLE: &str = "rustango_orgs";

/// The largest form these pages read.
const FORM_MAX: usize = 16 * 1024;

crate::register_admin_view!(
    TABLE,
    "provision",
    Method::GET,
    "New tenant",
    new_form,
    perm = "add"
);
crate::register_admin_view!(
    TABLE,
    "provision",
    Method::POST,
    "",
    new_submit,
    perm = "add"
);
crate::register_admin_view!(
    TABLE,
    "{id}/tenant",
    Method::GET,
    "Tenant actions",
    tenant_page
);
crate::register_admin_view!(
    TABLE,
    "{id}/setup",
    Method::POST,
    "",
    rerun_setup,
    perm = "change"
);
crate::register_admin_view!(
    TABLE,
    "{id}/purge",
    Method::POST,
    "",
    purge,
    perm = "delete"
);

// ------------------------------------------------------------- helpers

fn text(s: &str) -> AdminHtml {
    AdminHtml::text(s)
}

fn html(s: &str) -> AdminHtml {
    AdminHtml::trusted(s)
}

/// A page for a request that did not come through the admin.
fn not_admin() -> Response {
    StatusCode::FORBIDDEN.into_response()
}

fn crumbs(ctx: &AdminViewCtx) -> Vec<AdminCrumb> {
    vec![AdminCrumb::new(
        "Organizations",
        ctx.url(&format!("/{TABLE}")),
    )]
}

/// The page that says provisioning is off here.
fn no_provisioner(ctx: &AdminViewCtx) -> Response {
    ctx.render(
        AdminPage::new(
            "New tenant",
            text(
                "Tenant provisioning is not set up on this server. Turn it on \
                 (a migrations folder for tenants), then come back.",
            ),
        )
        .with_crumbs(crumbs(ctx))
        .with_status(StatusCode::NOT_FOUND),
    )
}

async fn read_form(req: Request<Body>) -> HashMap<String, String> {
    let Ok(bytes) = axum::body::to_bytes(req.into_body(), FORM_MAX).await else {
        return HashMap::new();
    };
    serde_urlencoded::from_bytes(&bytes).unwrap_or_default()
}

fn field<'a>(form: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    form.get(key).map(|v| v.trim()).filter(|v| !v.is_empty())
}

/// The `{id}` in `…/rustango_orgs/{id}/<suffix>`.
fn org_id(path: &str) -> Option<i64> {
    let mut parts = path.rsplit('/');
    parts.next()?;
    parts.next()?.parse().ok()
}

/// The org `{id}` names, read as the admin's own pages read it: outside the
/// row scope or hidden by a `view` hook it is a 404, refused by the
/// `action` hook a 403.
async fn scoped_org(pool: &Pool, parts: &Parts, action: &str) -> Result<Org, Response> {
    let not_found = || StatusCode::NOT_FOUND.into_response();
    let id = org_id(parts.uri.path()).ok_or_else(not_found)?;
    let model = <Org as crate::core::Model>::SCHEMA;
    let fields: Vec<_> = model.scalar_fields().collect();
    let query = crate::admin::queryset_hooks::RowScope::of(model, parts).by_pk(
        model,
        "id",
        crate::core::SqlValue::I64(id),
    );
    let row = crate::sql::select_one_row_as_json(&query, &fields, pool)
        .await
        .map_err(|e| ApiError::page_fault("admin tenants: reading the org", &e))?
        .filter(|row| is_allowed(TABLE, "view", parts, Some(row)))
        .ok_or_else(not_found)?;
    if !is_allowed(TABLE, action, parts, Some(&row)) {
        return Err(StatusCode::FORBIDDEN.into_response());
    }
    Org::objects()
        .where_(Org::id.eq(id))
        .first(pool)
        .await
        .map_err(|e| ApiError::page_fault("admin tenants: reading the org", &e))?
        .ok_or_else(not_found)
}

/// The app's `add` hook refuses this user, as it does the admin's own add form.
fn may_not_add(parts: &Parts) -> Option<Response> {
    (!is_allowed(TABLE, "add", parts, None)).then(|| StatusCode::FORBIDDEN.into_response())
}

fn requested_by() -> Option<String> {
    crate::admin::session::current().map(|s| s.username)
}

/// The steps a run recorded, as a table.
async fn run_steps(registry: &Pool, run_id: i64) -> AdminHtml {
    let events = store::events_since(registry, run_id, 0)
        .await
        .unwrap_or_default();
    let mut out = html("<table class=\"run-steps\"><thead><tr><th>Step</th><th>Status</th><th>Detail</th></tr></thead><tbody>");
    for e in events.iter().filter(|e| e.is_step()) {
        out = out
            .push(html("<tr><td><code>"))
            .push(text(&e.step))
            .push(html("</code></td><td>"))
            .push(text(&e.status))
            .push(html("</td><td>"))
            .push(text(&e.message))
            .push(html("</td></tr>"));
    }
    out.push(html("</tbody></table>"))
}

/// The run's row in this admin, for its full history.
fn run_link(ctx: &AdminViewCtx, run_id: i64) -> AdminHtml {
    html("<p><a href=\"")
        .push(text(
            &ctx.url(&format!("/rustango_provisioning_runs/{run_id}")),
        ))
        .push(html("\">Run #"))
        .push(text(&run_id.to_string()))
        .push(html("</a></p>"))
}

fn error_box(message: &str) -> AdminHtml {
    html("<div class=\"alert alert-error\" role=\"alert\">")
        .push(text(message))
        .push(html("</div>"))
}

// ------------------------------------------------------------ new tenant

fn form_body(
    ctx: &AdminViewCtx,
    p: &dyn TenantProvisioner,
    form: &HashMap<String, String>,
    error: Option<&str>,
) -> AdminHtml {
    let mut body = AdminHtml::default();
    if let Some(e) = error {
        body = body.push(error_box(e));
    }
    body = body
        .push(html("<form method=\"post\" class=\"edit-form\" action=\""))
        .push(text(&ctx.url(&format!("/{TABLE}/provision"))))
        .push(html("\">"))
        .push(ctx.csrf_input())
        .push(html("<input type=\"hidden\" name=\""))
        .push(html(form_once::FIELD))
        .push(html("\" value=\""))
        .push(text(&form_once::token()))
        .push(html("\">"))
        .push(html(
            "<p><label for=\"name\">Name</label><br>\
             <input type=\"text\" id=\"name\" name=\"name\" required autofocus maxlength=\"255\" \
             placeholder=\"Acme Corp\" value=\"",
        ))
        .push(text(field(form, "name").unwrap_or_default()))
        .push(html(
            "\"></p><p class=\"help\">The only field you need. The slug, the host and \
             the database are made from it.</p>\
             <details><summary>Advanced: choose the slug yourself</summary>\
             <p><input type=\"text\" name=\"slug\" maxlength=\"63\" \
             pattern=\"[a-z0-9]([a-z0-9\\-]*[a-z0-9])?\" placeholder=\"made from the name\" value=\"",
        ))
        .push(text(field(form, "slug").unwrap_or_default()))
        .push(html("\"></p></details>"));
    if let Some(rule) = p.database_name_rule() {
        body = body
            .push(html("<p class=\"help\">New databases are named by <code>"))
            .push(text(&rule))
            .push(html("</code>.</p>"));
    }
    if p.first_admin_handover().is_some() {
        body = body
            .push(html(
                "<p><label for=\"admin_email\">First admin's email (optional)</label><br>\
                 <input type=\"email\" id=\"admin_email\" name=\"admin_email\" maxlength=\"254\" value=\"",
            ))
            .push(text(field(form, "admin_email").unwrap_or_default()))
            .push(html("\"></p>"));
    }
    body.push(html(
        "<p><button type=\"submit\" class=\"btn btn-primary\">Create tenant</button></p></form>",
    ))
}

#[allow(clippy::unused_async)] // the view macro takes an async fn
async fn new_form(_pool: Pool, req: Request<Body>) -> Response {
    let Some(ctx) = AdminViewCtx::from_extensions(req.extensions()) else {
        return not_admin();
    };
    let (parts, _) = req.into_parts();
    if let Some(refused) = may_not_add(&parts) {
        return refused;
    }
    let Some(p) = provision::admin_provisioner() else {
        return no_provisioner(&ctx);
    };
    let body = form_body(&ctx, p.as_ref(), &HashMap::new(), None);
    ctx.render(AdminPage::new("New tenant", body).with_crumbs(crumbs(&ctx)))
}

async fn new_submit(_pool: Pool, req: Request<Body>) -> Response {
    let Some(ctx) = AdminViewCtx::from_extensions(req.extensions()) else {
        return not_admin();
    };
    let (parts, body) = req.into_parts();
    if let Some(refused) = may_not_add(&parts) {
        return refused;
    }
    let Some(p) = provision::admin_provisioner() else {
        return no_provisioner(&ctx);
    };
    let host = parts
        .headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let form = read_form(Request::from_parts(parts, body)).await;
    let again = |error: &str| {
        ctx.render(
            AdminPage::new(
                "New tenant",
                form_body(&ctx, p.as_ref(), &form, Some(error)),
            )
            .with_crumbs(crumbs(&ctx))
            .with_status(StatusCode::UNPROCESSABLE_ENTITY),
        )
    };
    let Some(name) = field(&form, "name") else {
        return again("Enter the tenant's name.");
    };
    let mut request = ProvisionRequest::named(name);
    if let Some(slug) = field(&form, "slug") {
        request.slug = slug.to_owned();
    }
    if let Some(email) = field(&form, "admin_email") {
        if p.first_admin_handover().is_none() {
            return again("This server cannot hand over a first admin; leave the email empty.");
        }
        match super::first_admin::FirstAdmin::new(email, None) {
            Ok(a) => request.first_admin = Some(a),
            Err(e) => return again(&e),
        }
    }
    let by = requested_by();
    let registry = p.registry();
    let key = form_once::key(&form, "name");
    match form_once::earlier(&registry, key.as_deref()).await {
        Ok(None) => {}
        Ok(Some(run_id)) => return already_sent(&ctx, run_id),
        Err(e) => {
            tracing::warn!(target: "rustango::tenancy::admin", error = %e, "tenant create failed");
            return again("Could not read the run history. Try again.");
        }
    }
    let (run, mut outcome) = match p.provision(&request, by.as_deref(), key.as_deref()).await {
        Ok(done) => done,
        Err(e) => {
            if let Some(run_id) = form_once::twin(&registry, key.as_deref()).await {
                return already_sent(&ctx, run_id);
            }
            audit_failed_create(&registry, &request).await;
            let msg = e.user_facing().unwrap_or_else(|| {
                tracing::warn!(target: "rustango::tenancy::admin", error = %e, "tenant create failed");
                "Could not create the tenant. The run history has the details.".to_owned()
            });
            return again(&msg);
        }
    };
    let run_id = run.id.get().copied().unwrap_or_default();
    audit(&registry, &outcome.slug, "create", run_id).await;
    let mut body = html("<p>Tenant <code>")
        .push(text(&outcome.slug))
        .push(html("</code> is ready.</p>"));
    let mut shows_link = false;
    if let (Some(handover), Some(_)) = (p.first_admin_handover(), &outcome.first_admin) {
        if let Err(e) = handover
            .hand_over_outcome(&registry, &mut outcome, host.as_deref())
            .await
        {
            tracing::warn!(target: "rustango::tenancy::admin", error = %e, "first admin handover failed");
        }
        if let Some(admin) = &outcome.first_admin {
            body = body.push(first_admin_note(admin, &handover.valid_for()));
            shows_link = admin.handover.as_ref().and_then(Handover::link).is_some();
        }
    }
    body = body
        .push(run_steps(&registry, run_id).await)
        .push(run_link(&ctx, run_id))
        .push(html("<p><a href=\""))
        .push(text(
            &ctx.url(&format!("/{TABLE}/{}/tenant", outcome.org_id)),
        ))
        .push(html("\">Tenant actions</a></p>"));
    let mut resp = ctx.render(AdminPage::new("Tenant created", body).with_crumbs(crumbs(&ctx)));
    if shows_link {
        super::first_admin::guard_link_page(resp.headers_mut());
    }
    resp
}

/// The row of an act on tenant `slug` in run `run_id`.
async fn audit(registry: &Pool, slug: &str, verb: &str, run_id: i64) {
    let detail = registry_audit::entry("run_id", run_id);
    registry_audit::tenant_or_log(registry, Door::Admin, slug, verb, detail).await;
}

/// The row of a create that failed. The org may be there all the same.
async fn audit_failed_create(registry: &Pool, request: &ProvisionRequest) {
    let name = registry_audit::entry("name", request.display_name.clone());
    // No slug was typed, and the one made from the name is not known here.
    let slug = match request.slug.as_str() {
        "" => "*",
        slug => slug,
    };
    registry_audit::record_or_log(registry, Door::Admin, TABLE, slug, "create_failed", name).await;
}

/// The answer to a second send of one form.
fn already_sent(ctx: &AdminViewCtx, run_id: i64) -> Response {
    let body = html(
        "<p>This form was already sent. Its first run makes the tenant; no second one was made. \
         For a first admin's link you did not see, run <code>manage set-password-link</code>.</p>",
    )
    .push(run_link(ctx, run_id));
    ctx.render(AdminPage::new("Form already sent", body).with_crumbs(crumbs(ctx)))
}

fn first_admin_note(admin: &super::first_admin::CreatedAdmin, valid_for: &str) -> AdminHtml {
    let user = text(&admin.username);
    match &admin.handover {
        Some(Handover::Mailed { to }) => html("<p>A set-password link for <code>")
            .push(user)
            .push(html("</code> was mailed to <code>"))
            .push(text(to))
            .push(html("</code>.</p>")),
        Some(Handover::ByApp) => html("<p>The app set up the first admin <code>")
            .push(user)
            .push(html("</code> and sends its own invitation.</p>")),
        Some(h) => match h.link() {
            Some(link) => html("<p>Give this set-password link to <code>")
                .push(user)
                .push(html(
                    "</code>. It is shown only now, works once, and expires in ",
                ))
                .push(text(valid_for))
                .push(html(
                    ".</p><p><input type=\"text\" readonly size=\"80\" value=\"",
                ))
                .push(text(link.expose()))
                .push(html("\"></p>")),
            None => html("<p>The first admin <code>").push(user).push(html(
                "</code> was created, but no link could be issued.</p>",
            )),
        },
        None => html("<p>The first admin <code>").push(user).push(html(
            "</code> was created, but no link could be issued.</p>",
        )),
    }
}

// -------------------------------------------------------- tenant actions

async fn tenant_page(pool: Pool, req: Request<Body>) -> Response {
    let Some(ctx) = AdminViewCtx::from_extensions(req.extensions()) else {
        return not_admin();
    };
    let (parts, _) = req.into_parts();
    let org = match scoped_org(&pool, &parts, "view").await {
        Ok(o) => o,
        Err(r) => return r,
    };
    let p = provision::admin_provisioner();
    let id = org.id.get().copied().unwrap_or_default();
    let mut body = html("<p>Tenant <code>")
        .push(text(&org.slug))
        .push(html("</code>"))
        .push(if org.active {
            html(" is live.</p>")
        } else {
            html(" is inactive.</p>")
        });

    if let Some(p) = &p {
        match p.tenant_status(&org.slug).await {
            Ok(Some(lines)) => {
                body = body.push(html("<h2>Status</h2><table>"));
                for l in &lines {
                    body = body
                        .push(html("<tr><th>"))
                        .push(text(&l.label))
                        .push(html("</th><td>"))
                        .push(text(&l.value))
                        .push(html("</td></tr>"));
                }
                body = body.push(html("</table>"));
            }
            Ok(None) => {}
            Err(e) => {
                let msg = e
                    .user_facing()
                    .unwrap_or_else(|| "Could not read the status.".to_owned());
                body = body.push(error_box(&msg));
            }
        }
    }
    let extra = super::TenantDatabase::app_databases(&pool, &org)
        .await
        .unwrap_or_default();
    if !extra.is_empty() {
        body = body.push(html("<h2>Databases the app made</h2><ul>"));
        for d in &extra {
            body = body
                .push(html("<li><code>"))
                .push(text(&d.database_name))
                .push(html("</code> on <code>"))
                .push(text(&d.server_name))
                .push(html("</code></li>"));
        }
        body = body.push(html("</ul>"));
    }

    let Some(p) = p else {
        body = body.push(html(
            "<p>Tenant provisioning is not set up on this server, so there are no actions.</p>",
        ));
        return ctx.render(AdminPage::new("Tenant actions", body).with_crumbs(crumbs(&ctx)));
    };
    if p.has_setup() && ctx.holds(TABLE, "change") {
        body = body
            .push(html("<h2>Setup</h2><form method=\"post\" action=\""))
            .push(text(&ctx.url(&format!("/{TABLE}/{id}/setup"))))
            .push(html("\">"))
            .push(ctx.csrf_input())
            .push(html(
                "<p>Runs the app's setup steps again. Steps that already ran do nothing.</p>\
                 <button type=\"submit\" class=\"btn btn-secondary\">Rerun setup</button></form>",
            ));
    }
    if ctx.holds(TABLE, "delete") {
        body = body
            .push(html("<h2>Purge</h2><form method=\"post\" action=\""))
            .push(text(&ctx.url(&format!("/{TABLE}/{id}/purge"))))
            .push(html("\">"))
            .push(ctx.csrf_input())
            .push(html(
                "<p>Drops the tenant's data, its database and the databases the app made, \
                 then removes it. This cannot be undone. Type the slug to confirm.</p>\
                 <p><input type=\"text\" name=\"confirm\" autocomplete=\"off\" placeholder=\"",
            ))
            .push(text(&org.slug))
            .push(html(
                "\"></p><p><label><input type=\"checkbox\" name=\"purge_database\" value=\"on\" checked> \
                 Drop its database too</label></p>\
                 <button type=\"submit\" class=\"btn btn-danger\">Purge tenant</button></form>",
            ));
    }
    ctx.render(
        AdminPage::new("Tenant actions", body)
            .with_subtitle(org.slug.clone())
            .with_crumbs(crumbs(&ctx)),
    )
}

async fn rerun_setup(pool: Pool, req: Request<Body>) -> Response {
    let Some(ctx) = AdminViewCtx::from_extensions(req.extensions()) else {
        return not_admin();
    };
    let Some(p) = provision::admin_provisioner() else {
        return no_provisioner(&ctx);
    };
    let (parts, _) = req.into_parts();
    let org = match scoped_org(&pool, &parts, "change").await {
        Ok(o) => o,
        Err(r) => return r,
    };
    let registry = p.registry();
    let by = requested_by();
    let run = match store::open_operation_run(&registry, store::RunKind::Setup, &org, by.as_deref())
        .await
    {
        Ok(r) => r,
        Err(e) => return done_page(&ctx, "Rerun setup", Err(e), None).await,
    };
    let run_id = run.id.get().copied().unwrap_or_default();
    audit(&registry, &org.slug, "rerun_setup", run_id).await;
    let result = p.setup_in_run(run_id, &org.slug).await;
    done_page(&ctx, "Rerun setup", result, Some((&registry, run_id))).await
}

async fn purge(pool: Pool, req: Request<Body>) -> Response {
    let Some(ctx) = AdminViewCtx::from_extensions(req.extensions()) else {
        return not_admin();
    };
    let Some(p) = provision::admin_provisioner() else {
        return no_provisioner(&ctx);
    };
    let (parts, body) = req.into_parts();
    let org = match scoped_org(&pool, &parts, "delete").await {
        Ok(o) => o,
        Err(r) => return r,
    };
    let form = read_form(Request::from_parts(parts, body)).await;
    if field(&form, "confirm") != Some(org.slug.as_str()) {
        let body = error_box(&format!(
            "Type `{}` exactly to confirm. Nothing was destroyed.",
            org.slug
        ));
        return ctx.render(
            AdminPage::new("Purge", body)
                .with_crumbs(crumbs(&ctx))
                .with_status(StatusCode::UNPROCESSABLE_ENTITY),
        );
    }
    let registry = p.registry();
    let by = requested_by();
    let run = match store::open_operation_run(&registry, store::RunKind::Purge, &org, by.as_deref())
        .await
    {
        Ok(r) => r,
        Err(e) => return done_page(&ctx, "Purge", Err(e), None).await,
    };
    let run_id = run.id.get().copied().unwrap_or_default();
    // Before the outcome: a purge that stops half-way has destroyed something too.
    audit(&registry, &org.slug, "tenant_purge", run_id).await;
    let purge_database = field(&form, "purge_database").is_some();
    let brand = p.brand_storage();
    let result = super::decommission::spawn_purge(p, run_id, org.slug, purge_database, brand)
        .await
        .unwrap_or_else(|e| {
            Err(TenancyError::Validation(format!(
                "the purge task stopped: {e}"
            )))
        })
        .map(|_| ());
    done_page(&ctx, "Purge", result, Some((&registry, run_id))).await
}

/// The result of a run, with its steps.
async fn done_page(
    ctx: &AdminViewCtx,
    title: &str,
    result: Result<(), TenancyError>,
    run: Option<(&Pool, i64)>,
) -> Response {
    let mut body = match &result {
        Ok(()) => html("<p>Done.</p>"),
        Err(e) => error_box(
            &e.user_facing()
                .unwrap_or_else(|| "It failed. The run's steps say where.".to_owned()),
        ),
    };
    if let Some((registry, run_id)) = run {
        body = body
            .push(run_steps(registry, run_id).await)
            .push(run_link(ctx, run_id));
    }
    let status = if result.is_ok() {
        StatusCode::OK
    } else {
        StatusCode::UNPROCESSABLE_ENTITY
    };
    ctx.render(
        AdminPage::new(title, body)
            .with_crumbs(crumbs(ctx))
            .with_status(status),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_org_id_comes_from_the_path() {
        assert_eq!(org_id("/admin/rustango_orgs/42/tenant"), Some(42));
        assert_eq!(org_id("/admin/rustango_orgs/x/tenant"), None);
    }

    #[test]
    fn the_tenant_pages_are_registered() {
        let views = crate::admin::custom_views::for_table(TABLE);
        let labels: Vec<_> = views.iter().map(|v| (v.suffix, v.label)).collect();
        assert!(labels.contains(&("provision", "New tenant")), "{labels:?}");
        assert!(
            labels.contains(&("{id}/tenant", "Tenant actions")),
            "{labels:?}"
        );
    }

    #[test]
    fn the_list_and_a_row_link_their_own_pages() {
        use crate::admin::custom_views::view_links;
        let list = view_links(TABLE, None, &|_| true);
        assert_eq!(list, vec![("New tenant", "provision".to_owned())]);
        let row = view_links(TABLE, Some("7"), &|_| true);
        assert_eq!(row, vec![("Tenant actions", "7/tenant".to_owned())]);
        // A user the view does not admit sees no button.
        assert!(view_links(TABLE, None, &|_| false).is_empty());
    }
}
