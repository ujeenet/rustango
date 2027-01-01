//! Admin hooks for invites and links: every write here is superuser-only.

use crate::admin::derived_fields::{text, DeriveContext, DeriveFuture};
use crate::admin::{session, AdminCrumb, AdminError, AdminHtml, AdminPage, AdminViewCtx, Builder};
use crate::auth::object_permissions;
#[cfg(feature = "tenancy")]
use crate::auth::sso::LinkSource;
use crate::auth::sso::SsoLink;
use crate::core::{Model as _, SqlValue};
use crate::http::api_errors::ApiError;
use crate::sql;
use crate::sql::{Auto, Pool, PoolTx};
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{TimeDelta, Utc};

use super::signup::{InviteTarget, RoleNames};
use super::SsoInvite;

/// How long a re-link invite stays good.
#[cfg(feature = "tenancy")]
const RELINK_DAYS: i64 = 7;

/// The signed-in admin user, if a real one (not an impersonating operator).
fn current_user_id() -> Option<i64> {
    session::current().and_then(|s| s.user_id)
}

/// Admin hook: store the target and roles in canonical form, refuse what does
/// not parse, and stamp `invited_by` on a new invite.
pub(crate) fn admin_invite<'a>(ctx: DeriveContext<'a>) -> DeriveFuture<'a> {
    let DeriveContext { values, before, .. } = ctx;
    let out = (|| {
        for (col, v) in values.iter_mut() {
            match (*col, &*v) {
                ("target", SqlValue::String(raw)) => {
                    let t: InviteTarget = raw.parse().map_err(|e| format!("target: {e}"))?;
                    *v = SqlValue::String(t.to_string());
                }
                ("target", _) => return Err("target: expected an email or a domain".into()),
                ("roles", SqlValue::String(raw)) => {
                    let r: RoleNames = raw.parse().map_err(|e| format!("roles: {e}"))?;
                    *v = if r.is_empty() {
                        SqlValue::Null
                    } else {
                        SqlValue::String(r.to_string())
                    };
                }
                _ => {}
            }
        }
        // An edit sends only the changed fields: the target may be the stored one.
        let domain = text(values, before, "target")
            .and_then(|t| t.parse().ok())
            .is_some_and(|t| matches!(t, InviteTarget::Domain(_)));
        if domain
            && !has_value(values, before, "max_uses")
            && !has_value(values, before, "expires_at")
        {
            return Err(DOMAIN_LIMIT.into());
        }
        if before.is_none() {
            values.retain(|(c, _)| *c != "invited_by" && *c != "uses");
            if let Some(id) = current_user_id() {
                values.push(("invited_by", SqlValue::I64(id)));
            }
        }
        Ok(())
    })();
    Box::pin(async move { out })
}

/// A domain invite admits a whole domain: it must run out.
const DOMAIN_LIMIT: &str = "a domain invite needs max uses or an expiry";

/// Whether the write (else the stored row) sets `column`.
fn has_value(
    values: &[(&'static str, SqlValue)],
    before: Option<&serde_json::Value>,
    column: &str,
) -> bool {
    match values.iter().find(|(c, _)| *c == column) {
        Some((_, SqlValue::Null)) => false,
        Some((_, SqlValue::String(s))) => !s.trim().is_empty(),
        Some(_) => true,
        None => before
            .and_then(|b| b.get(column))
            .is_some_and(|v| !v.is_null()),
    }
}

inventory::submit! {
    crate::admin::derived_fields::AdminDerivedField::new("rustango_sso_invites", admin_invite)
}

/// The posted value of `name`, as typed.
fn posted<'f>(form: &'f [(String, String)], name: &str) -> Option<&'f str> {
    form.iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

/// The invites a bulk form asks for, one per target.
///
/// # Errors
/// The first target or field that does not parse.
pub(crate) fn bulk_invites(
    form: &[(String, String)],
    invited_by: Option<i64>,
) -> Result<Vec<SsoInvite>, String> {
    let field = |name: &str| posted(form, name).map(str::trim).filter(|v| !v.is_empty());
    let roles: Option<RoleNames> = field("roles")
        .map(str::parse)
        .transpose()
        .map_err(|e| format!("roles: {e}"))?;
    let max_uses = field("max_uses")
        .map(|v| v.parse::<i32>().ok().filter(|n| *n > 0))
        .map(|n| n.ok_or("max uses: a positive number"))
        .transpose()?;
    let days = field("expires_in_days")
        .map(|v| v.parse::<i64>().ok().filter(|n| (1..=3650).contains(n)))
        .map(|n| n.ok_or("expires in days: 1 to 3650"))
        .transpose()?;
    let provider = field("provider_slug").map(str::to_owned);
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    // Paste or CSV: one target per line or cell; a header line is skipped.
    for raw in field("targets")
        .unwrap_or_default()
        .split([',', ';', '\n', '\r', '\t', ' '])
        .map(|t| t.trim().trim_matches('"'))
        .filter(|t| {
            !t.is_empty() && !t.eq_ignore_ascii_case("email") && !t.eq_ignore_ascii_case("target")
        })
    {
        let target: InviteTarget = raw.parse().map_err(|e| format!("`{raw}`: {e}"))?;
        if matches!(target, InviteTarget::Domain(_)) && max_uses.is_none() && days.is_none() {
            return Err(format!("`{raw}`: {DOMAIN_LIMIT}"));
        }
        let target = target.to_string();
        if !seen.insert(target.clone()) {
            continue;
        }
        out.push(SsoInvite {
            id: Auto::Unset,
            provider_slug: provider.clone(),
            target,
            roles: roles
                .as_ref()
                .filter(|r| !r.is_empty())
                .map(ToString::to_string),
            expires_at: days.map(|d| Utc::now() + TimeDelta::days(d)),
            max_uses,
            uses: 0,
            used_at: None,
            used_by: None,
            invited_by,
            link_user_id: None,
            link_key: None,
            created_at: Auto::Unset,
        });
    }
    if out.is_empty() {
        return Err("no targets".into());
    }
    Ok(out)
}

/// The bulk form's inputs after the targets: name, label, note, `inputmode`.
const BULK_INPUTS: [(&str, &str, &str, &str); 4] = [
    ("roles", "Roles", "Optional", "text"),
    ("provider_slug", "Provider slug", "Empty: any", "text"),
    ("max_uses", "Max uses each", "Empty: unlimited", "numeric"),
    (
        "expires_in_days",
        "Expires in days",
        "Empty: never",
        "numeric",
    ),
];

/// The bulk form in the admin's frame. After a refusal it says why and holds
/// what was `typed`.
fn bulk_page(ctx: &AdminViewCtx, refused: Option<&str>, typed: &[(String, String)]) -> Response {
    let (text, html) = (AdminHtml::text, |h: &str| AdminHtml::trusted(h));
    let value = |name: &str| text(posted(typed, name).unwrap_or_default());
    let field = |name: &str, label: &str, note: &str, input: AdminHtml| {
        html(r#"<div class="field"><div class="field-head"><label for=""#)
            .push(text(name))
            .push(html(r#"">"#))
            .push(text(label))
            .push(html(r#"</label><span class="field-note">"#))
            .push(text(note))
            .push(html("</span></div>"))
            .push(input)
            .push(html("</div>"))
    };
    let mut body = html(r#"<form method="post" class="change-form">"#).push(ctx.csrf_input());
    if let Some(why) = refused {
        body = body
            .push(html(
                r#"<div class="error error-summary" role="alert"><div><strong>No invite was added.</strong> "#,
            ))
            .push(text(why))
            .push(html("</div></div>"));
    }
    // A textarea drops its first line break.
    let targets = html(r#"<textarea name="targets" id="targets" rows="12" required>"#)
        .push(html("\n"))
        .push(value("targets"))
        .push(html("</textarea>"));
    body = body
        .push(html(
            r#"<fieldset class="form-fieldset"><div class="form-grid">"#,
        ))
        .push(field(
            "targets",
            "Emails or domains",
            "Paste, or a CSV column",
            targets,
        ));
    for (name, label, note, mode) in BULK_INPUTS {
        let input = html(r#"<input type="text" name=""#)
            .push(text(name))
            .push(html(r#"" id=""#))
            .push(text(name))
            .push(html(r#"" inputmode=""#))
            .push(text(mode))
            .push(html(r#"" value=""#))
            .push(value(name))
            .push(html(r#"">"#));
        body = body.push(field(name, label, note, input));
    }
    body = body.push(html(
        r#"</div></fieldset><div class="action-row form-submit-row"><button type="submit" class="btn btn-primary">Add invites</button></div></form>"#,
    ));
    let schema = SsoInvite::SCHEMA;
    let list = AdminCrumb::new(
        schema.display_label_plural(),
        ctx.url(&format!("/{}", schema.table)),
    );
    let status = match refused {
        Some(_) => StatusCode::BAD_REQUEST,
        None => StatusCode::OK,
    };
    ctx.render(
        AdminPage::new("Add invites", body)
            .with_crumbs(vec![list])
            .with_status(status),
    )
}

/// The request's admin context, when it may add invites.
fn inviting(parts: &Parts) -> Result<AdminViewCtx, Response> {
    AdminViewCtx::from_extensions(&parts.extensions)
        .filter(|_| session::superuser_or_open(parts))
        .ok_or_else(|| ApiError::forbidden("permission denied").into_response())
}

async fn bulk_get(_pool: Pool, req: Request<Body>) -> Response {
    let (parts, _) = req.into_parts();
    match inviting(&parts) {
        Ok(ctx) => bulk_page(&ctx, None, &[]),
        Err(refused) => refused,
    }
}

async fn bulk_post(pool: Pool, req: Request<Body>) -> Response {
    use axum::response::Redirect;
    let (parts, body) = req.into_parts();
    let ctx = match inviting(&parts) {
        Ok(ctx) => ctx,
        Err(refused) => return refused,
    };
    let invited_by = session::from_extensions(&parts.extensions).and_then(|s| s.user_id);
    let Ok(body) = axum::body::to_bytes(body, 1 << 20).await else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let form: Vec<(String, String)> = serde_urlencoded::from_bytes(&body).unwrap_or_default();
    let invites = match bulk_invites(&form, invited_by) {
        Ok(i) => i,
        Err(e) => return bulk_page(&ctx, Some(&e), &form),
    };
    if let Err(e) = insert_all(&pool, invites).await {
        return ApiError::page_fault("add invites", &e);
    }
    Redirect::to(".").into_response()
}

/// Insert every invite, or none.
async fn insert_all(pool: &Pool, invites: Vec<SsoInvite>) -> Result<(), crate::sql::ExecError> {
    let mut tx = sql::write_tx(pool).await?;
    for mut i in invites {
        i.insert_tx(&mut tx).await?;
    }
    Ok(tx.commit().await?)
}

crate::register_admin_view!(
    "rustango_sso_invites",
    "bulk",
    Method::GET,
    "Add invites in bulk",
    bulk_get,
    perm = "add",
);

crate::register_admin_view!(
    "rustango_sso_invites",
    "bulk",
    Method::POST,
    "",
    bulk_post,
    perm = "add",
);

crate::auth::object_permissions::register_framework_object_permission!(
    "rustango_sso_links",
    "unlink",
    object_permissions::superuser_only
);
crate::auth::object_permissions::register_framework_object_permission!(
    "rustango_sso_links",
    "relink",
    object_permissions::superuser_only
);

/// The `SsoLink` admin actions: unlink, and re-link on the next sign-in.
pub(crate) fn register_link_actions(b: Builder) -> Builder {
    use crate::admin::ActionPerm;
    let pool = b.pool().clone();
    b.register_action(
        "rustango_sso_links",
        "unlink",
        ActionPerm::Delete,
        |mut ctx| {
            Box::pin(async move {
                let pks = ctx.pks();
                unlink(ctx.tx(), pks).await.map_err(AdminError::Internal)
            })
        },
    )
    .register_action(
        "rustango_sso_links",
        "relink",
        ActionPerm::Delete,
        move |mut ctx| {
            let pool = pool.clone();
            Box::pin(async move {
                let pks = ctx.pks();
                relink(&pool, ctx.tx(), pks)
                    .await
                    .map_err(AdminError::Internal)
            })
        },
    )
}

/// Delete each link in the admin action's `tx`.
///
/// # Errors
/// The failed delete; the caller rolls `tx` back.
pub async fn unlink(tx: &mut PoolTx<'_>, pks: &[SqlValue]) -> Result<(), String> {
    for pk in pks {
        let query = SsoLink::objects()
            .filter("id", pk.clone())
            .compile_delete()
            .map_err(|e| e.to_string())?;
        sql::delete_tx(&query, tx)
            .await
            .map_err(|e| format!("unlink: {e}"))?;
    }
    Ok(())
}

/// Delete each link and leave a one-use invite that links its user again on
/// the next sign-in by the user's verified email. Every link is checked
/// first, as the sign-in will (never a superuser; a role holder only when
/// the provider links staff), on `pool`; then all are re-linked in the
/// admin action's `tx`, which commits them with its audit rows, or none.
///
/// # Errors
/// The first link that cannot be re-linked, naming why; nothing written.
pub async fn relink(pool: &Pool, tx: &mut PoolTx<'_>, pks: &[SqlValue]) -> Result<(), String> {
    #[cfg(feature = "tenancy")]
    {
        use crate::auth::sso::link::AccountLookup as _;
        use crate::sql::FetcherPool as _;
        let invited_by = current_user_id();
        // The checks read committed rows on `pool` before `tx` writes; the
        // account and provider readers have no transaction form.
        let mut planned = Vec::new();
        for pk in pks {
            let Some(link) = SsoLink::objects()
                .filter("id", pk.clone())
                .fetch(pool)
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .next()
            else {
                continue;
            };
            let who = format!("link {}", link.subject);
            if link.provider_source == LinkSource::Admin.as_str() {
                return Err(format!(
                    "{who}: admin links are never re-linked; unlink and add a link instead"
                ));
            }
            let user = crate::tenancy::member_auth::find_tenant_user(pool, link.user_id)
                .await
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("{who}: the linked user is gone; unlink instead"))?;
            if user.is_superuser {
                return Err(format!(
                    "{who}: a superuser is never re-linked by email; add the link by hand"
                ));
            }
            let email: super::EmailAddr = user
                .email
                .as_deref()
                .ok_or_else(|| format!("{who}: the user has no email to re-link by"))?
                .parse()
                .map_err(|e| format!("{who}: the user's email: {e}"))?;
            let account = crate::tenancy::member_auth::TenantAccounts(pool)
                .by_id(link.user_id)
                .await?
                .ok_or_else(|| format!("{who}: the linked user is gone; unlink instead"))?;
            if account.privileged && !links_staff(pool, &link).await {
                return Err(format!(
                    "{who}: the user holds a role and the provider does not email-link \
                     role holders (allow_email_link_staff); add the link by hand"
                ));
            }
            // Only a sign-in through the old link's provider may use the invite.
            let key = crate::auth::sso::ProviderKey::of_link(&link)
                .ok_or_else(|| format!("{who}: the link names an unknown provider source"))?;
            let invite = SsoInvite {
                id: Auto::Unset,
                provider_slug: None,
                target: email.as_str().to_owned(),
                roles: None,
                expires_at: Some(Utc::now() + TimeDelta::days(RELINK_DAYS)),
                max_uses: Some(1),
                uses: 0,
                used_at: None,
                used_by: None,
                invited_by,
                link_user_id: Some(link.user_id),
                link_key: Some(key.fingerprint()),
                created_at: Auto::Unset,
            };
            planned.push((pk.clone(), invite));
        }
        for (pk, mut invite) in planned {
            let query = SsoLink::objects()
                .filter("id", pk)
                .compile_delete()
                .map_err(|e| e.to_string())?;
            sql::delete_tx(&query, tx)
                .await
                .map_err(|e| format!("unlink: {e}"))?;
            invite
                .insert_tx(tx)
                .await
                .map_err(|e| format!("invite: {e}"))?;
        }
        Ok(())
    }
    #[cfg(not(feature = "tenancy"))]
    {
        let _ = (pool, tx, pks);
        Err("re-link needs tenant users".into())
    }
}

/// Whether the provider of `link` may email-link a role holder, as a
/// sign-in reads it. A shared provider's row is in the registry, out of
/// reach here: no.
#[cfg(feature = "tenancy")]
async fn links_staff(pool: &Pool, link: &SsoLink) -> bool {
    if link.provider_source != LinkSource::Tenant.as_str() {
        return false;
    }
    crate::auth::sso::provider::read_rules::<crate::auth::sso::SsoProvider>(pool, link.provider_id)
        .await
        .1
        .is_ok_and(|s| s.allow_email_link_staff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_invite_hook_canonicalises_and_refuses() {
        let mut ok = vec![
            ("target", SqlValue::String(" Ann@Client.org ".into())),
            ("roles", SqlValue::String("Viewer, ,Editor".into())),
            ("uses", SqlValue::I32(5)),
        ];
        admin_invite(DeriveContext::new(&mut ok, None))
            .await
            .unwrap();
        assert_eq!(ok[0].1, SqlValue::String("ann@client.org".into()));
        assert_eq!(ok[1].1, SqlValue::String("Viewer, Editor".into()));
        assert!(
            !ok.iter().any(|(c, _)| *c == "uses"),
            "a new invite starts unused"
        );
        let mut bad = vec![("target", SqlValue::String("gmail".into()))];
        assert!(admin_invite(DeriveContext::new(&mut bad, None))
            .await
            .is_err());
    }

    #[test]
    fn bulk_form_takes_a_paste_or_a_csv_column() {
        let form = |targets: &str, extra: &[(&str, &str)]| {
            let mut f = vec![("targets".to_owned(), targets.to_owned())];
            f.extend(
                extra
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
            );
            f
        };
        let got = bulk_invites(
            &form(
                "email\n\"Ann@client.org\"\nbob@client.org, @Partner.org\nann@client.org",
                &[("roles", "Viewer"), ("max_uses", "1")],
            ),
            Some(3),
        )
        .unwrap();
        let targets: Vec<&str> = got.iter().map(|i| i.target.as_str()).collect();
        assert_eq!(
            targets,
            ["ann@client.org", "bob@client.org", "@partner.org"]
        );
        assert!(got
            .iter()
            .all(|i| i.max_uses == Some(1) && i.invited_by == Some(3)));
        assert_eq!(got[0].roles.as_deref(), Some("Viewer"));
        assert!(bulk_invites(&form("gmail", &[]), None).is_err());
        assert!(bulk_invites(&form("a@b.org", &[("max_uses", "0")]), None).is_err());
        assert!(bulk_invites(&form("", &[]), None).is_err());
    }

    /// A domain invite must run out: max uses or an expiry, in the form and in bulk.
    #[tokio::test]
    async fn a_domain_invite_needs_a_limit() {
        let target = |t: &str| ("target", SqlValue::String(t.into()));
        let mut open = vec![target("@client.org"), ("max_uses", SqlValue::Null)];
        assert!(admin_invite(DeriveContext::new(&mut open, None))
            .await
            .is_err());
        let mut limited = vec![target("@client.org"), ("max_uses", SqlValue::I32(5))];
        admin_invite(DeriveContext::new(&mut limited, None))
            .await
            .unwrap();
        let mut email = vec![target("ann@client.org")];
        admin_invite(DeriveContext::new(&mut email, None))
            .await
            .unwrap();
        // An edit keeps the stored expiry.
        let before = serde_json::json!({"expires_at": "2030-01-01T00:00:00Z", "max_uses": null});
        let mut edit = vec![target("*.client.org")];
        admin_invite(DeriveContext::new(&mut edit, Some(&before)))
            .await
            .unwrap();
        let mut gmail = vec![target("@gmail.com"), ("max_uses", SqlValue::I32(5))];
        assert!(admin_invite(DeriveContext::new(&mut gmail, None))
            .await
            .is_err());

        let form = |extra: &[(&str, &str)]| {
            let mut f = vec![("targets".to_owned(), "@client.org".to_owned())];
            f.extend(
                extra
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
            );
            f
        };
        assert!(bulk_invites(&form(&[]), None).is_err());
        assert!(bulk_invites(&form(&[("expires_in_days", "7")]), None).is_ok());
    }
}
