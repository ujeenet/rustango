//! Shared SSO providers (registry-wide, `admin-sso`).
//!
//! A provider defined here (`SharedSsoProvider`, registry scope) is
//! offered on every tenant's login page. Each tenant manages its own
//! providers (`SsoProvider`) from its own admin. Both lists merge at
//! login; the tenant one wins on a slug clash.

use std::collections::HashMap;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, Response, StatusCode};
use axum::response::IntoResponse as _;
use axum::Extension;
use serde::{Deserialize, Serialize};
use tera::Context;

use super::flash::{redirect, Flash};
use super::{auth, emit_registry_audit, inject_op_brand, registry_fault, render, ConsoleState};
use crate::admin::shown;
use crate::core::tenant::Org;
use crate::core::{Column as _, Model as _};
use crate::sql::{ExecError, FetcherPool as _};
use crate::tenancy::server::{tenant_link, LinkApex};
use crate::tenancy::sso::{callback_path, SharedSsoProvider};

/// Stands in for the slug in a callback URL template; the form script swaps it.
const SLUG_MARK: &str = "<slug>";

/// The add / edit form as posted. Also the re-render prefill, so the
/// secret is never serialized back into the page.
#[derive(Deserialize, Serialize, Default)]
#[serde(default)]
pub(super) struct SharedSsoForm {
    slug: String,
    label: String,
    kind: String,
    issuer_url: String,
    client_id: String,
    #[serde(skip_serializing)]
    client_secret: String,
    scopes: String,
    sort_order: String,
    enabled: String,
    allow_email_link: String,
    allowed_email_domains: String,
    blocked_email_domains: String,
    allowed_idp_tenants: String,
    allowed_hosted_domains: String,
    required_claims: String,
    sso_only: String,
    auto_deactivate_after_days: String,
    session_ttl_secs: String,
    superuser_session_ttl_secs: String,
    pages: String,
    central_callback: String,
    /// The hidden marks of what the edit form showed.
    #[serde(flatten, skip_serializing)]
    rest: HashMap<String, String>,
}

/// The model's fields that the edit form offers, but the secret.
fn editable() -> impl Iterator<Item = &'static crate::core::FieldSchema> {
    let texts = SharedSsoForm::blank().texts();
    SharedSsoProvider::SCHEMA
        .scalar_fields()
        .filter(move |f| f.name != "slug" && texts.contains_key(f.name))
}

fn on(b: bool) -> String {
    if b { "on" } else { "" }.to_owned()
}

fn num(v: Option<i64>) -> String {
    v.map(|n| n.to_string()).unwrap_or_default()
}

/// A blank or positive whole number.
fn positive(name: &str, raw: &str) -> Result<Option<i64>, String> {
    match raw.trim() {
        "" => Ok(None),
        s => match s.parse::<i64>() {
            Ok(n) if n > 0 => Ok(Some(n)),
            _ => Err(format!("{name} must be a positive whole number")),
        },
    }
}

fn opt(s: &str) -> Option<String> {
    Some(s.trim().to_owned()).filter(|s| !s.is_empty())
}

impl SharedSsoForm {
    /// The blank add form: enabled, generic OIDC.
    fn blank() -> Self {
        Self {
            kind: "oidc".into(),
            sort_order: "0".into(),
            enabled: on(true),
            ..Self::default()
        }
    }

    /// The edit form for a saved row; the secret stays blank.
    fn of(row: &SharedSsoProvider) -> Self {
        Self {
            slug: row.slug.clone(),
            label: row.label.clone(),
            kind: row.kind.clone(),
            issuer_url: row.issuer_url.clone().unwrap_or_default(),
            client_id: row.client_id.clone(),
            client_secret: String::new(),
            scopes: row.scopes.clone().unwrap_or_default(),
            sort_order: row.sort_order.to_string(),
            enabled: on(row.enabled),
            allow_email_link: on(row.allow_email_link),
            allowed_email_domains: row.allowed_email_domains.clone().unwrap_or_default(),
            blocked_email_domains: row.blocked_email_domains.clone().unwrap_or_default(),
            allowed_idp_tenants: row.allowed_idp_tenants.clone().unwrap_or_default(),
            allowed_hosted_domains: row.allowed_hosted_domains.clone().unwrap_or_default(),
            required_claims: match &row.required_claims {
                serde_json::Value::Object(o) if o.is_empty() => String::new(),
                serde_json::Value::Null => String::new(),
                v => v.to_string(),
            },
            sso_only: on(row.sso_only),
            auto_deactivate_after_days: num(row.auto_deactivate_after_days.map(i64::from)),
            session_ttl_secs: num(row.session_ttl_secs),
            superuser_session_ttl_secs: num(row.superuser_session_ttl_secs),
            pages: row.pages.clone().unwrap_or_default(),
            central_callback: on(row.central_callback),
            rest: HashMap::new(),
        }
    }

    /// The fields by name as the page shows them; never the secret.
    fn texts(&self) -> HashMap<String, String> {
        serde_json::to_value(self)
            .and_then(serde_json::from_value)
            .unwrap_or_default()
    }

    /// The hidden marks for the edit page: of the values shown, or after a
    /// refused save the ones it posted.
    fn marks(&self, refused: bool) -> String {
        let texts = self.texts();
        let again = refused.then_some((&self.rest, ""));
        editable()
            .map(|f| shown::hidden_input(SharedSsoProvider::SCHEMA, f, &texts[f.name], "", again))
            .collect()
    }

    /// Take each field left as shown from `row`, so another operator's edit
    /// stays. Gives the fields that change, or `None` for a form without marks.
    fn settle(&mut self, row: &SharedSsoProvider) -> Option<Vec<&'static str>> {
        if !shown::marked(SharedSsoProvider::SCHEMA, &self.rest) {
            return None;
        }
        let (mut posted, stored) = (self.texts(), Self::of(row).texts());
        let mut changed = Vec::new();
        let mut form = self.rest.clone();
        form.extend(posted.clone());
        for f in editable() {
            if shown::untouched(SharedSsoProvider::SCHEMA, f, &form) {
                posted.insert(f.name.to_owned(), stored[f.name].clone());
            } else if posted[f.name] != stored[f.name] {
                changed.push(f.name);
            }
        }
        let secret = std::mem::take(&mut self.client_secret);
        let rest = std::mem::take(&mut self.rest);
        *self = serde_json::to_value(posted)
            .and_then(serde_json::from_value)
            .unwrap_or_default();
        (self.client_secret, self.rest) = (secret, rest);
        if !self.client_secret.is_empty() {
            changed.push("client_secret");
        }
        Some(changed)
    }

    /// Check the form and write it onto `row`. A blank secret keeps the
    /// saved one (create requires one); the slug is the caller's. `can_seal`:
    /// a secret key is set, without which saving the encrypted secret panics.
    fn apply(
        &self,
        row: &mut SharedSsoProvider,
        creating: bool,
        can_seal: bool,
    ) -> Result<(), String> {
        if !can_seal {
            return Err(format!(
                "{} is not set, so the client secret cannot be stored",
                crate::crypto::aead::KEY_VAR
            ));
        }
        let label = self.label.trim();
        let client_id = self.client_id.trim();
        if label.is_empty() {
            return Err("the button label is required".into());
        }
        if client_id.is_empty() {
            return Err("the client ID is required".into());
        }
        let sort_order = match self.sort_order.trim() {
            "" => 0,
            s => s
                .parse::<i32>()
                .map_err(|_| "sort order must be a whole number".to_owned())?,
        };
        let kind = self.kind.trim();
        let issuer_url = opt(&self.issuer_url);
        crate::auth::sso::check_provider(kind, issuer_url.as_deref()).map_err(|e| e.to_string())?;
        for (name, value, max) in [
            ("button label", label, 150),
            ("issuer URL", issuer_url.as_deref().unwrap_or(""), 255),
            ("client ID", client_id, 255),
            ("scopes", self.scopes.trim(), 255),
        ] {
            if value.chars().count() > max {
                return Err(format!("{name} must be at most {max} characters"));
            }
        }
        if creating && self.client_secret.is_empty() {
            return Err("the client secret is required".into());
        }
        // The same parsers as the admin, so a saved row always parses.
        let list = |col: &str, raw: &str, max: usize| {
            let v = crate::auth::sso::policy::normalise_list(col, raw)?;
            match &v {
                Some(s) if s.len() > max => Err(format!(
                    "{} must be at most {max} characters",
                    col.replace('_', " ")
                )),
                _ => Ok(v),
            }
        };
        let allowed = list("allowed_email_domains", &self.allowed_email_domains, 2000)?;
        let blocked = list("blocked_email_domains", &self.blocked_email_domains, 2000)?;
        let tenants = list("allowed_idp_tenants", &self.allowed_idp_tenants, 1000)?;
        let hosted = list("allowed_hosted_domains", &self.allowed_hosted_domains, 1000)?;
        let pages = list("pages", &self.pages, 255)?;
        let central = self.central_callback == "on";
        // Without the host the begin would answer `config` on every tenant.
        if central && !matches!(crate::tenancy::sso_central::sso_central_host(), Ok(Some(_))) {
            return Err(
                "central callback needs a central SSO host: set [tenancy] sso_central_host \
                 or RUSTANGO_SSO_CENTRAL_HOST"
                    .into(),
            );
        }
        let claims = match self.required_claims.trim() {
            "" => serde_json::json!({}),
            s => crate::text::json::parse_max(s, 64 * 1024)
                .map_err(|e| format!("required claims: {e}"))?,
        };
        crate::auth::sso::policy::RequiredClaims::parse(&claims).map_err(|e| e.to_string())?;
        let max = crate::auth::sso::policy::MAX_DEACTIVATE_DAYS;
        let days = positive("deactivate after days", &self.auto_deactivate_after_days)?
            .map(|d| {
                i32::try_from(d)
                    .ok()
                    .filter(|_| d <= max)
                    .ok_or_else(|| format!("deactivate after days must be at most {max}"))
            })
            .transpose()?;
        let ttl = positive("session seconds", &self.session_ttl_secs)?;
        let su_ttl = positive(
            "superuser session seconds",
            &self.superuser_session_ttl_secs,
        )?;
        row.label = label.to_owned();
        row.kind = kind.to_owned();
        row.issuer_url = issuer_url;
        row.client_id = client_id.to_owned();
        if !self.client_secret.is_empty() {
            row.client_secret = crate::orm::casts::Cast::new(self.client_secret.clone());
        }
        row.scopes = opt(&self.scopes);
        row.sort_order = sort_order;
        row.enabled = self.enabled == "on";
        row.allow_email_link = self.allow_email_link == "on";
        row.allowed_email_domains = allowed;
        row.blocked_email_domains = blocked;
        row.allowed_idp_tenants = tenants;
        row.allowed_hosted_domains = hosted;
        row.required_claims = claims;
        row.sso_only = self.sso_only == "on";
        row.auto_deactivate_after_days = days;
        row.session_ttl_secs = ttl;
        row.superuser_session_ttl_secs = su_ttl;
        row.pages = pages;
        row.central_callback = central;
        Ok(())
    }
}

/// Builds the redirect URIs an operator registers at the IdP: one per
/// tenant host, so a pattern plus an example on a real tenant.
struct Callbacks {
    login_url: String,
    example: Option<(Org, Option<String>, LinkApex)>,
}

impl Callbacks {
    async fn load(state: &ConsoleState, headers: &HeaderMap, apex: Option<LinkApex>) -> Self {
        let example = Org::objects()
            .where_(Org::active.eq(true))
            .order_by(&[("slug", false)])
            .limit(1)
            .fetch(&state.registry)
            .await
            .ok()
            .and_then(|v| v.into_iter().next())
            .map(|org| {
                let host = headers
                    .get(header::HOST)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                (org, host, apex.unwrap_or_default())
            });
        Self {
            login_url: state.tenant_login_url.clone(),
            example,
        }
    }

    /// `{ pattern, example?, example_tenant? }` for `slug`.
    fn view(&self, slug: &str) -> serde_json::Value {
        let path = callback_path(&self.login_url, slug);
        let (tenant, example, why) = match &self.example {
            Some((org, host, apex)) => match tenant_link(org, &path, host.as_deref(), apex) {
                Ok(link) => (Some(&org.slug), Some(link), None),
                // Say why there is no example rather than drop it.
                Err(e) => (Some(&org.slug), None, e.user_facing()),
            },
            None => (None, None, None),
        };
        serde_json::json!({
            "pattern": format!("https://<tenant host>{path}"),
            "example": example,
            "example_tenant": tenant,
            "example_error": why,
        })
    }
}

fn base_ctx(state: &ConsoleState, op: &auth::Operator) -> Context {
    let mut ctx = Context::new();
    inject_op_brand(&mut ctx, &state.op_brand);
    ctx.insert("section", "sso");
    ctx.insert("operator_username", &op.username);
    ctx.insert("edit_enabled", &state.pools.is_some());
    // The kind presets are `SsoProvider`'s; the form's text is the shared model's own.
    let kinds: Vec<(&str, &str)> = <crate::auth::sso::SsoProvider as crate::core::Model>::SCHEMA
        .field("kind")
        .and_then(|f| f.choices)
        .unwrap_or_default()
        .to_vec();
    ctx.insert("kinds", &kinds);
    ctx.insert("slug_mark", SLUG_MARK);
    super::insert_field_text(
        &mut ctx,
        <crate::tenancy::sso::SharedSsoProvider as crate::core::Model>::SCHEMA,
    );
    ctx
}

/// The `?error=` / `?notice=` a redirect left (the flash layer checks them).
#[derive(Deserialize)]
pub(super) struct MessagesQuery {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    notice: Option<String>,
}

/// The list's columns, read raw; `client_secret` last, only to see if it opens.
const LIST_COLUMNS: &[&str] = &[
    "id",
    "slug",
    "label",
    "kind",
    "issuer_url",
    "client_id",
    "enabled",
    "allow_email_link",
    "sort_order",
    "client_secret",
];

/// One list row for the template; `unreadable` when the secret does not open
/// under the current (or previous) key. The secret itself is never shown.
fn list_row(row: Vec<crate::core::SqlValue>, callbacks: &Callbacks) -> serde_json::Value {
    use crate::orm::casts::CastValue as _;
    let mut out = serde_json::Map::new();
    for (col, v) in LIST_COLUMNS.iter().zip(row) {
        if *col == "client_secret" {
            let opens = match &v {
                crate::core::SqlValue::String(s) => {
                    crate::orm::casts::EncryptedString::from_db(s).is_ok()
                }
                _ => false,
            };
            out.insert("unreadable".into(), serde_json::json!(!opens));
        } else {
            out.insert((*col).into(), v.into_json().unwrap_or_default());
        }
    }
    let slug = out.get("slug").and_then(|s| s.as_str()).unwrap_or_default();
    out.insert("callback".into(), callbacks.view(slug));
    serde_json::Value::Object(out)
}

#[allow(clippy::too_many_arguments)]
async fn render_list(
    state: &ConsoleState,
    op: &auth::Operator,
    callbacks: &Callbacks,
    form: &SharedSsoForm,
    status: StatusCode,
    error: Option<&str>,
    notice: Option<&str>,
) -> Response<Body> {
    // Raw columns: one secret sealed under another key must not fail the page.
    let rows = match SharedSsoProvider::objects()
        .order_by(&[("sort_order", false)])
        .values_list(LIST_COLUMNS)
        .fetch(&state.registry)
        .await
    {
        Ok(r) => r,
        Err(e) => return registry_fault("operator_console", &e),
    };
    let central = crate::tenancy::sso_central::sso_central_host()
        .ok()
        .flatten();
    let mut view = Vec::with_capacity(rows.len());
    for r in rows {
        let mut v = list_row(r, callbacks);
        // A central row has one redirect URI, on the central host.
        if let (Some(c), Some(id)) = (&central, v["id"].as_i64()) {
            let source = crate::auth::sso::link::LinkSource::Shared;
            if crate::tenancy::sso_central::uses_central(&state.registry, source, id).await
                == Ok(true)
            {
                let slug = v["slug"].as_str().unwrap_or_default().to_owned();
                v["callback"] = serde_json::json!({ "pattern": c.callback_uri(&slug) });
            }
        }
        view.push(v);
    }
    let mut ctx = base_ctx(state, op);
    ctx.insert("providers", &view);
    ctx.insert("creating", &true);
    ctx.insert("f", form);
    ctx.insert("callback", &callbacks.view(SLUG_MARK));
    ctx.insert("error", &error);
    ctx.insert("notice", &notice);
    with_status(render(state, "op_sso_shared.html", &ctx), status)
}

fn with_status(mut resp: Response<Body>, status: StatusCode) -> Response<Body> {
    if resp.status().is_success() {
        *resp.status_mut() = status;
    }
    resp
}

pub(super) async fn list(
    State(state): State<ConsoleState>,
    Extension(op): Extension<auth::Operator>,
    apex: Option<Extension<LinkApex>>,
    headers: HeaderMap,
    Query(q): Query<MessagesQuery>,
) -> Response<Body> {
    let callbacks = Callbacks::load(&state, &headers, apex.map(|Extension(a)| a)).await;
    render_list(
        &state,
        &op,
        &callbacks,
        &SharedSsoForm::blank(),
        StatusCode::OK,
        q.error.as_deref(),
        q.notice.as_deref(),
    )
    .await
}

/// A new row with every column at its default.
fn new_row(slug: String) -> SharedSsoProvider {
    let mut row = SharedSsoProvider::new(slug, "", "", "");
    row.label = String::new();
    row
}

pub(super) async fn create(
    State(state): State<ConsoleState>,
    Extension(op): Extension<auth::Operator>,
    apex: Option<Extension<LinkApex>>,
    headers: HeaderMap,
    crate::http::Form(form): crate::http::Form<SharedSsoForm>,
) -> Response<Body> {
    let mut row = new_row(form.slug.trim().to_owned());
    let outcome = async {
        if row.slug.len() > 64 || crate::core::validators::validate_slug(&row.slug).is_err() {
            return Err("slug must be 1-64 letters, digits, `_` or `-`".to_owned());
        }
        form.apply(&mut row, true, crate::crypto::aead::env_key().is_some())?;
        let taken = format!("a shared provider `{}` already exists", row.slug);
        use crate::sql::ExistsPool as _;
        let exists = SharedSsoProvider::objects()
            .where_(SharedSsoProvider::slug.eq(row.slug.clone()))
            .exists(&state.registry)
            .await;
        if matches!(exists, Ok(true)) {
            return Err(taken);
        }
        match row.insert(&state.registry).await {
            Err(e) if e.is_unique_violation() => Err(taken),
            other => Ok(other),
        }
    }
    .await;
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return registry_fault("create failed", &e),
        Err(msg) => {
            let callbacks = Callbacks::load(&state, &headers, apex.map(|Extension(a)| a)).await;
            return render_list(
                &state,
                &op,
                &callbacks,
                &form,
                StatusCode::BAD_REQUEST,
                Some(&msg),
                None,
            )
            .await;
        }
    }
    let id = match row.id.require() {
        Ok(id) => id,
        Err(e) => return super::unsaved_response(e),
    };
    audit(&state, &op, id, "sso_shared_create", detail(&row, None)).await;
    redirect(
        "/sso-shared",
        Flash::Notice(&format!(
            "added `{}` — register its callback URL at the IdP",
            row.slug
        )),
    )
}

/// What an audit row records: never the secret, only whether it changed.
fn detail(
    row: &SharedSsoProvider,
    secret_replaced: Option<bool>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut d = serde_json::Map::new();
    d.insert("slug".into(), serde_json::json!(row.slug));
    d.insert("kind".into(), serde_json::json!(row.kind));
    d.insert("enabled".into(), serde_json::json!(row.enabled));
    d.insert(
        "allow_email_link".into(),
        serde_json::json!(row.allow_email_link),
    );
    for (k, v) in [
        ("allowed_email_domains", &row.allowed_email_domains),
        ("blocked_email_domains", &row.blocked_email_domains),
        ("allowed_idp_tenants", &row.allowed_idp_tenants),
        ("allowed_hosted_domains", &row.allowed_hosted_domains),
        ("pages", &row.pages),
    ] {
        d.insert(k.into(), serde_json::json!(v));
    }
    d.insert("required_claims".into(), row.required_claims.clone());
    d.insert(
        "central_callback".into(),
        serde_json::json!(row.central_callback),
    );
    if let Some(replaced) = secret_replaced {
        d.insert("issuer_url".into(), serde_json::json!(row.issuer_url));
        d.insert("client_id".into(), serde_json::json!(row.client_id));
        d.insert("secret_replaced".into(), serde_json::json!(replaced));
    }
    d
}

async fn fetch(state: &ConsoleState, id: i64) -> Result<Option<SharedSsoProvider>, Response<Body>> {
    SharedSsoProvider::objects()
        .filter("id", id)
        .fetch(&state.registry)
        .await
        .map(|v| v.into_iter().next())
        .map_err(|e| registry_fault("operator_console", &e))
}

fn not_found() -> Response<Body> {
    redirect("/sso-shared", Flash::Error("no such shared provider"))
}

#[allow(clippy::too_many_arguments)]
fn render_edit(
    state: &ConsoleState,
    op: &auth::Operator,
    id: i64,
    callbacks: &Callbacks,
    form: &SharedSsoForm,
    status: StatusCode,
    error: Option<&str>,
) -> Response<Body> {
    let mut ctx = base_ctx(state, op);
    ctx.insert("id", &id);
    ctx.insert("creating", &false);
    ctx.insert("f", form);
    ctx.insert("marks", &form.marks(error.is_some()));
    ctx.insert("callback", &callbacks.view(&form.slug));
    ctx.insert("error", &error);
    with_status(render(state, "op_sso_shared_edit.html", &ctx), status)
}

pub(super) async fn edit_form(
    State(state): State<ConsoleState>,
    Extension(op): Extension<auth::Operator>,
    apex: Option<Extension<LinkApex>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response<Body> {
    let row = match fetch(&state, id).await {
        Ok(Some(r)) => r,
        Ok(None) => return not_found(),
        Err(resp) => return resp,
    };
    let callbacks = Callbacks::load(&state, &headers, apex.map(|Extension(a)| a)).await;
    render_edit(
        &state,
        &op,
        id,
        &callbacks,
        &SharedSsoForm::of(&row),
        StatusCode::OK,
        None,
    )
}

/// Update in place: the id stays, so tenant users' links to it survive.
/// The slug is the IdP callback key and stays too.
pub(super) async fn edit_submit(
    State(state): State<ConsoleState>,
    Extension(op): Extension<auth::Operator>,
    apex: Option<Extension<LinkApex>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    crate::http::Form(mut form): crate::http::Form<SharedSsoForm>,
) -> Response<Body> {
    let can_seal = crate::crypto::aead::env_key().is_some();
    let registry = state.registry.clone();
    // Locked from the read to the write: `save` writes every column.
    let saved = crate::sql::atomic(&state.registry, move |_| {
        Box::pin(async move {
            let row = SharedSsoProvider::objects()
                .filter("id", id)
                .select_for_update()
                .fetch(&registry)
                .await?;
            let Some(mut row) = row.into_iter().next() else {
                return Ok::<_, ExecError>(Edit::Gone);
            };
            form.slug = row.slug.clone();
            let changed = form.settle(&row);
            if changed.as_ref().is_some_and(Vec::is_empty) {
                return Ok(Edit::Nothing(row.slug));
            }
            if let Err(msg) = form.apply(&mut row, false, can_seal) {
                return Ok(Edit::Refused(Box::new(form), msg));
            }
            row.save(&registry).await?;
            let mut d = detail(&row, Some(!form.client_secret.is_empty()));
            // The entry shows what changed, beside the row's name.
            if let Some(changed) = changed {
                d.retain(|k, _| {
                    k == "slug" || k == "secret_replaced" || changed.contains(&k.as_str())
                });
                d.insert("fields".into(), serde_json::json!(changed));
            }
            Ok(Edit::Saved(row.slug, d))
        })
    })
    .await;
    let (slug, d) = match saved {
        Ok(Edit::Saved(slug, d)) => (slug, d),
        Ok(Edit::Gone) => return not_found(),
        Ok(Edit::Nothing(slug)) => {
            let why = format!("nothing to change in `{slug}`");
            return redirect("/sso-shared", Flash::Notice(&why));
        }
        Ok(Edit::Refused(form, msg)) => {
            let callbacks = Callbacks::load(&state, &headers, apex.map(|Extension(a)| a)).await;
            let bad = StatusCode::BAD_REQUEST;
            return render_edit(&state, &op, id, &callbacks, &form, bad, Some(&msg));
        }
        Err(e) => return registry_fault("update failed", &e),
    };
    audit(&state, &op, id, "sso_shared_update", d).await;
    redirect("/sso-shared", Flash::Notice(&format!("updated `{slug}`")))
}

/// How [`edit_submit`]'s transaction ended.
enum Edit {
    Saved(String, serde_json::Map<String, serde_json::Value>),
    Nothing(String),
    Refused(Box<SharedSsoForm>, String),
    Gone,
}

/// Audit a shared provider change; these rows decide sign-in for every tenant.
async fn audit(
    state: &ConsoleState,
    op: &auth::Operator,
    id: i64,
    verb: &str,
    detail: serde_json::Map<String, serde_json::Value>,
) {
    emit_registry_audit(
        &state.registry,
        SharedSsoProvider::SCHEMA.table,
        &id.to_string(),
        op,
        verb,
        detail,
    )
    .await;
}

/// The wanted `allow_email_link` value, `on` or `off`.
#[derive(Deserialize)]
pub(super) struct EmailLinkForm {
    allow_email_link: String,
}

/// Set `allow_email_link` in place (only that column), so the id and its links survive.
pub(super) async fn set_email_link(
    State(state): State<ConsoleState>,
    Extension(op): Extension<auth::Operator>,
    Path(id): Path<i64>,
    crate::http::Form(form): crate::http::Form<EmailLinkForm>,
) -> Response<Body> {
    use crate::sql::UpdaterPool as _;
    let allow = match form.allow_email_link.as_str() {
        "on" => true,
        "off" => false,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                "allow_email_link must be on or off",
            )
                .into_response()
        }
    };
    match SharedSsoProvider::objects()
        .filter("id", id)
        .update()
        .set("allow_email_link", allow)
        .execute(&state.registry)
        .await
    {
        Ok(1) => {
            let mut detail = serde_json::Map::new();
            detail.insert("allow_email_link".into(), serde_json::json!(allow));
            audit(&state, &op, id, "sso_shared_email_link", detail).await;
            redirect("/sso-shared", Flash::Notice("email linking updated"))
        }
        Ok(_) => (StatusCode::NOT_FOUND, "no such shared provider").into_response(),
        Err(e) => registry_fault("update failed", &e),
    }
}

pub(super) async fn delete(
    State(state): State<ConsoleState>,
    Extension(op): Extension<auth::Operator>,
    Path(id): Path<i64>,
) -> Response<Body> {
    // The slug alone: a row whose secret no longer opens must still go.
    let slug = match SharedSsoProvider::objects()
        .filter("id", id)
        .values_list(&["slug"])
        .fetch(&state.registry)
        .await
    {
        Ok(rows) => match rows.into_iter().next().and_then(|r| r.into_iter().next()) {
            Some(crate::core::SqlValue::String(s)) => s,
            _ => return (StatusCode::NOT_FOUND, "no such shared provider").into_response(),
        },
        Err(e) => return registry_fault("operator_console", &e),
    };
    if let Err(e) = SharedSsoProvider::objects()
        .filter("id", id)
        .delete_on(&state.registry)
        .await
    {
        return registry_fault("delete failed", &e);
    }
    let mut detail = serde_json::Map::new();
    detail.insert("slug".into(), serde_json::json!(slug));
    audit(&state, &op, id, "sso_shared_delete", detail).await;
    redirect("/sso-shared", Flash::Notice(&format!("deleted `{slug}`")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without a secret key the form is refused, not saved (which would panic).
    #[test]
    fn saving_needs_a_secret_key() {
        let form = SharedSsoForm {
            label: "Corp".into(),
            kind: "google".into(),
            client_id: "cid".into(),
            client_secret: "cs".into(),
            ..SharedSsoForm::blank()
        };
        let mut row = new_row("corp".into());
        let err = form.apply(&mut row, true, false).unwrap_err();
        assert!(err.contains("RUSTANGO_SECRET_KEY"), "{err}");
        assert!(form.apply(&mut row, true, true).is_ok());
    }

    /// A day count past the cap is refused: the idle sweep's date math stays in range.
    #[test]
    fn deactivate_days_are_capped() {
        let form = |days: &str| SharedSsoForm {
            label: "Corp".into(),
            kind: "google".into(),
            client_id: "cid".into(),
            client_secret: "cs".into(),
            auto_deactivate_after_days: days.into(),
            ..SharedSsoForm::blank()
        };
        let mut row = new_row("corp".into());
        let err = form("36501").apply(&mut row, true, true).unwrap_err();
        assert!(err.contains("at most 36500"), "{err}");
        assert!(form("36500").apply(&mut row, true, true).is_ok());
    }
}
