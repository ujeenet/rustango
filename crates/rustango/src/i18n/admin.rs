//! Admin UI to edit translations.
//!
//! A pivoted editor over the [`crate::i18n::db`] override layer: one row
//! per translation key, one editable column per locale, plus a per-locale
//! coverage summary. Saving upserts each changed `(locale, key)` into
//! `rustango_translations` (the editable DB layer) so
//! operators fix typos — and fill coverage gaps (a blank cell for an
//! existing key) — without a redeploy.
//!
//! It can view, edit and persist, shows coverage, adds a brand-new key
//! (footer row), deletes a key (per-row
//! checkbox → all locales), exports the whole catalog as JSON
//! (`…/export.json`), and gates **writes** on superuser: with session
//! auth on (the default), the POST handler refuses anyone else with 403
//! and records [`crate::admin::AdminSession::actor`] as `updated_by`. An
//! admin mounted without session auth (open / proxied) has no superuser to
//! check, so writes stay open there, consistent with the rest of that
//! admin's surface. Where the table is read-only, nobody writes and the
//! grid is plain text. Reads (the grid + export) stay at the admin login gate.
//!
//! Not provided yet: a `seed-translations` manage verb (needs a
//! locales-dir wired into the `Cli`) and a fine-grained
//! `auth.edit_translations` permission codename (superuser is the gate
//! for now).
//!
//! Mounted as an admin custom view on the `rustango_translations` model
//! (so it inherits the admin's login gate):
//! `GET`/`POST {admin_prefix}/rustango_translations/editor`. The app must
//! register the `Translation` model with its admin Builder for the route
//! to mount (the editor is otherwise inert).
//!
//! The render + apply logic are free functions so they're unit-testable
//! without an HTTP harness; the registered handlers are thin glue.
//!
//! After a save the editor reloads every translator the app registered with
//! [`crate::i18n::db::register_live_translator`]. Other replicas stay stale
//! until they call [`crate::i18n::db::refresh_overrides`].

#[cfg(feature = "admin")]
use crate::admin::{session, AdminError, AdminViewCtx};
#[cfg(feature = "admin")]
use crate::core::Model as _;
#[cfg(feature = "admin")]
use crate::http::api_errors::ApiError;
#[cfg(feature = "admin")]
use crate::http::Form;
#[cfg(feature = "admin")]
use crate::i18n::db;
#[cfg(feature = "admin")]
use crate::sql::ExecError;
#[cfg(feature = "admin")]
use axum::body::Body;
#[cfg(feature = "admin")]
use axum::http::request::Parts;
#[cfg(feature = "admin")]
use axum::http::{Method, Request, StatusCode};
#[cfg(feature = "admin")]
use axum::response::{IntoResponse, Response};
use std::collections::{BTreeMap, HashMap};

#[cfg(feature = "admin")]
use crate::i18n::db::{all, delete_key, delete_override, upsert};
// Only the `admin`-gated functions below take a pool, so the import follows
// the same gate — it was unconditional and warned in every admin-less build.
#[cfg(feature = "admin")]
use crate::sql::Pool;

/// A single key's value across the active locales, for the pivoted grid.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyRow {
    pub key: String,
    /// `value` per locale, aligned with the column order passed to
    /// [`pivot`]. `None` = no row for that (locale, key) (a coverage gap).
    pub values: Vec<Option<String>>,
}

/// Group flat `Translation` rows into the pivoted `(locales, key-rows)`
/// shape the editor renders. Locales are sorted; keys are sorted.
#[must_use]
pub fn pivot(rows: &[(String, String, String)]) -> (Vec<String>, Vec<KeyRow>) {
    use std::collections::BTreeSet;
    let mut locales: BTreeSet<String> = BTreeSet::new();
    // key -> locale -> value
    let mut by_key: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (locale, key, value) in rows {
        locales.insert(locale.clone());
        by_key
            .entry(key.clone())
            .or_default()
            .insert(locale.clone(), value.clone());
    }
    let locales: Vec<String> = locales.into_iter().collect();
    let key_rows = by_key
        .into_iter()
        .map(|(key, per_locale)| KeyRow {
            values: locales
                .iter()
                .map(|loc| per_locale.get(loc).cloned())
                .collect(),
            key,
        })
        .collect();
    (locales, key_rows)
}

/// A coverage summary: per-locale count of keys missing a (non-empty)
/// value, given the pivoted grid.
#[must_use]
pub fn coverage_gaps(locales: &[String], rows: &[KeyRow]) -> Vec<(String, usize)> {
    locales
        .iter()
        .enumerate()
        .map(|(i, loc)| {
            let missing = rows
                .iter()
                .filter(|r| r.values.get(i).map_or(true, |v| v.is_none()))
                .count();
            (loc.clone(), missing)
        })
        .collect()
}

/// Render the editor page HTML. Inputs are named `tr:<locale>:<key>` so
/// the POST handler can recover the `(locale, key)` pair. `escape` is the
/// admin's HTML escaper.
#[must_use]
pub fn render_editor(
    locales: &[String],
    rows: &[KeyRow],
    action: &str,
    escape: impl Fn(&str) -> String,
) -> String {
    render_grid(locales, rows, Some(action), escape)
}

/// [`render_editor`]; without an `action` the grid is shown but not editable.
fn render_grid(
    locales: &[String],
    rows: &[KeyRow],
    action: Option<&str>,
    escape: impl Fn(&str) -> String,
) -> String {
    let mut h = String::with_capacity(1024 + rows.len() * 128);
    h.push_str("<h1>Translations</h1>");
    // Coverage panel.
    let gaps = coverage_gaps(locales, rows);
    h.push_str("<p class=\"coverage\">");
    for (loc, missing) in &gaps {
        h.push_str(&format!(
            "<span>{}: {}</span> ",
            escape(loc),
            if *missing == 0 {
                "complete".to_owned()
            } else {
                format!("{missing} missing")
            }
        ));
    }
    h.push_str("</p>");
    h.push_str(r#"<p class="export"><a href="export.json">Export JSON</a></p>"#);

    if let Some(action) = action {
        h.push_str(&format!(
            "<form method=\"post\" action=\"{}\">",
            escape(action)
        ));
        // The editor mounts under the admin's CSRF layer.
        #[cfg(feature = "admin")]
        h.push_str(&crate::admin::current_csrf_input());
    }
    h.push_str("<table><thead><tr><th>key</th>");
    for loc in locales {
        h.push_str(&format!("<th>{}</th>", escape(loc)));
    }
    if action.is_some() {
        h.push_str("<th>delete</th>");
    }
    h.push_str("</tr></thead><tbody>");
    for row in rows {
        h.push_str(&format!("<tr><td>{}</td>", escape(&row.key)));
        for (i, loc) in locales.iter().enumerate() {
            let val = row.values.get(i).and_then(Option::as_deref).unwrap_or("");
            let (l, k, v) = (escape(loc), escape(&row.key), escape(val));
            if action.is_none() {
                h.push_str(&format!("<td>{v}</td>"));
                continue;
            }
            // A text input would drop the line breaks; a textarea drops the first one.
            let cell = if val.contains(['\n', '\r']) {
                format!("<textarea name=\"tr:{l}:{k}\">\n{v}</textarea>")
            } else {
                format!("<input name=\"tr:{l}:{k}\" value=\"{v}\">")
            };
            // `orig:` carries the shown value, so a save writes only what changed.
            h.push_str(&format!(
                "<td>{cell}<input type=\"hidden\" name=\"orig:{l}:{k}\" value=\"{v}\"></td>"
            ));
        }
        // Per-row "delete this key" (removes every locale's override).
        if action.is_some() {
            h.push_str(&format!(
                "<td><input type=\"checkbox\" name=\"delkey:{}\"></td>",
                escape(&row.key)
            ));
        }
        h.push_str("</tr>");
    }
    h.push_str("</tbody>");
    if action.is_none() {
        h.push_str("</table>");
        return h;
    }
    // Footer: add a brand-new key across the active locales. The key goes
    // in `newkey`; each locale's value in `newval:<locale>`.
    h.push_str("<tfoot><tr><td><input name=\"newkey\" placeholder=\"new key\"></td>");
    for loc in locales {
        h.push_str(&format!(
            "<td><input name=\"newval:{}\" placeholder=\"{}\"></td>",
            escape(loc),
            escape(loc)
        ));
    }
    h.push_str("<td></td></tr></tfoot>");
    h.push_str("</table><button type=\"submit\">Save</button></form>");
    h
}

/// Parse the editor POST body (`tr:<locale>:<key>=<value>` pairs) into
/// `(locale, key, value)` edits. Form keys not matching the `tr:` prefix
/// are ignored. The locale segment can't contain `:`; the key may.
#[must_use]
pub fn parse_edits(form: &[(String, String)]) -> Vec<(String, String, String)> {
    form.iter()
        .filter_map(|(name, value)| {
            let rest = name.strip_prefix("tr:")?;
            let (locale, key) = rest.split_once(':')?;
            if locale.is_empty() || key.is_empty() {
                return None;
            }
            Some((locale.to_owned(), key.to_owned(), value.clone()))
        })
        .collect()
}

/// Parse the "add new key" footer of the editor POST body: `newkey` names
/// the key, each `newval:<locale>` carries that locale's value. Returns
/// one `(locale, key, value)` edit per **non-empty** `newval`. An empty
/// `newkey` (or no non-empty values) yields nothing.
#[must_use]
pub fn parse_new_key(form: &[(String, String)]) -> Vec<(String, String, String)> {
    let key = form
        .iter()
        .find(|(n, _)| n == "newkey")
        .map_or("", |(_, v)| v.trim());
    if key.is_empty() {
        return Vec::new();
    }
    form.iter()
        .filter_map(|(name, value)| {
            let locale = name.strip_prefix("newval:")?;
            if locale.is_empty() || value.is_empty() {
                return None;
            }
            Some((locale.to_owned(), key.to_owned(), value.clone()))
        })
        .collect()
}

/// Parse the per-row delete checkboxes (`delkey:<key>`) from the editor
/// POST body. An HTML checkbox only submits when ticked, so any present
/// `delkey:<key>` marks that key for deletion (all locales). Returns the
/// keys to drop.
#[must_use]
pub fn parse_deletes(form: &[(String, String)]) -> Vec<String> {
    form.iter()
        .filter_map(|(name, _)| name.strip_prefix("delkey:").map(str::to_owned))
        .filter(|k| !k.is_empty())
        .collect()
}

/// Render the override catalog as a locale-keyed JSON object —
/// `{"<locale>": {"<key>": "<value>", …}, …}` — for the editor's
/// "Export JSON" link / backup. Locales and keys are sorted (`BTreeMap`)
/// so the output is deterministic; pretty-printed.
#[must_use]
pub fn export_json(rows: &[(String, String, String)]) -> String {
    let mut by_locale: BTreeMap<&str, BTreeMap<&str, &str>> = BTreeMap::new();
    for (locale, key, value) in rows {
        by_locale
            .entry(locale.as_str())
            .or_default()
            .insert(key.as_str(), value.as_str());
    }
    serde_json::to_string_pretty(&by_locale).unwrap_or_else(|_| "{}".to_owned())
}

/// The edits that change something: an empty cell is a gap that falls
/// back to the file catalog, so it is never written as `""`.
#[must_use]
pub fn changed_edits<'a>(
    current: &[(String, String, String)],
    edits: &'a [(String, String, String)],
) -> Vec<&'a (String, String, String)> {
    let current: HashMap<(&str, &str), &str> = current
        .iter()
        .map(|(l, k, v)| ((l.as_str(), k.as_str()), v.as_str()))
        .collect();
    edits
        .iter()
        .filter(|(l, k, v)| {
            !v.is_empty() && current.get(&(l.as_str(), k.as_str())) != Some(&v.as_str())
        })
        .collect()
}

/// Parse the hidden `orig:<locale>:<key>` fields: the values the page
/// showed, as `(locale, key, value)`.
#[must_use]
pub fn parse_shown(form: &[(String, String)]) -> Vec<(String, String, String)> {
    form.iter()
        .filter_map(|(name, value)| {
            let (locale, key) = name.strip_prefix("orig:")?.split_once(':')?;
            (!locale.is_empty() && !key.is_empty())
                .then(|| (locale.to_owned(), key.to_owned(), value.clone()))
        })
        .collect()
}

/// The `(locale, key)` cells an operator emptied: shown non-empty, posted
/// back blank. A gap filled by someone else after the page loaded
/// was shown blank, so it is never cleared.
#[must_use]
pub fn cleared_cells<'a>(
    shown: &[(String, String, String)],
    edits: &'a [(String, String, String)],
) -> Vec<(&'a str, &'a str)> {
    let shown: HashMap<(&str, &str), &str> = shown
        .iter()
        .map(|(l, k, v)| ((l.as_str(), k.as_str()), v.as_str()))
        .collect();
    edits
        .iter()
        .filter(|(l, k, v)| {
            v.is_empty()
                && shown
                    .get(&(l.as_str(), k.as_str()))
                    .is_some_and(|s| !s.is_empty())
        })
        .map(|(l, k, _)| (l.as_str(), k.as_str()))
        .collect()
}

/// Upsert each edit that [`changed_edits`] keeps, skipping one whose key
/// the table cannot hold. Returns the count written. `updated_by` records
/// the operator.
///
/// # Errors
/// As the ORM upsert path ([`crate::sql::ExecError`]).
#[cfg(feature = "admin")]
pub async fn apply_edits(
    pool: &Pool,
    edits: &[(String, String, String)],
    updated_by: &str,
) -> Result<usize, ExecError> {
    let writes = storable_changes(&editor_rows(pool).await?, edits);
    write_edits(pool, &writes, updated_by).await?;
    Ok(writes.len())
}

/// The edits [`changed_edits`] keeps whose key the table can hold.
#[cfg(feature = "admin")]
fn storable_changes(
    current: &[(String, String, String)],
    edits: &[(String, String, String)],
) -> Vec<(String, String, String)> {
    changed_edits(current, edits)
        .into_iter()
        .filter(|(locale, key, _)| db::storable(locale, key))
        .cloned()
        .collect()
}

/// Upsert each of `writes` as `updated_by`.
#[cfg(feature = "admin")]
async fn write_edits(
    pool: &Pool,
    writes: &[(String, String, String)],
    updated_by: &str,
) -> Result<(), ExecError> {
    for (locale, key, value) in writes {
        upsert(pool, locale, key, value, updated_by).await?;
    }
    Ok(())
}

/// Delete each `(locale, key)` override, so those locales fall back to
/// their files. Returns the rows removed.
///
/// # Errors
/// As the ORM delete path ([`crate::sql::ExecError`]).
#[cfg(feature = "admin")]
pub async fn apply_clears(pool: &Pool, cells: &[(&str, &str)]) -> Result<u64, ExecError> {
    let mut removed = 0;
    for (locale, key) in cells {
        removed += delete_override(pool, locale, key).await?;
    }
    Ok(removed)
}

/// Drop the cells posted back as the page showed them, so a save keeps what
/// someone else wrote there meanwhile. A changed cell gets LF line breaks.
#[cfg(feature = "admin")]
fn drop_untouched(shown: &[(String, String, String)], edits: &mut Vec<(String, String, String)>) {
    use crate::forms::input_value::{echoes_text, lf};
    let shown: HashMap<(&str, &str), &str> = shown
        .iter()
        .map(|(l, k, v)| ((l.as_str(), k.as_str()), v.as_str()))
        .collect();
    edits.retain_mut(|(l, k, v)| {
        let same = shown
            .get(&(l.as_str(), k.as_str()))
            .is_some_and(|s| echoes_text(v, s));
        *v = lf(v);
        !same
    });
}

/// Apply one editor POST body in one transaction: emptied cells, edits
/// and the new key, then the delete-checked keys, so a key both edited
/// and checked ends up deleted.
///
/// # Errors
/// As the ORM write paths ([`crate::sql::ExecError`]); nothing is written.
#[cfg(feature = "admin")]
pub async fn apply_form(
    pool: &Pool,
    form: &[(String, String)],
    updated_by: &str,
) -> Result<(), ExecError> {
    let mut edits = parse_edits(form);
    let shown = parse_shown(form);
    let clears: Vec<(String, String)> = cleared_cells(&shown, &edits)
        .into_iter()
        .map(|(l, k)| (l.to_owned(), k.to_owned()))
        .collect();
    drop_untouched(&shown, &mut edits);
    edits.extend(parse_new_key(form));
    // Read before the block, whose reads would not see its own writes; a
    // cell this save clears is gone by the time the edits run.
    let mut current = editor_rows(pool).await?;
    current.retain(|(l, k, _)| !clears.iter().any(|(cl, ck)| cl == l && ck == k));
    let writes = storable_changes(&current, &edits);
    let deletes = parse_deletes(form);
    let (p, updated_by) = (pool.clone(), updated_by.to_owned());
    crate::sql::atomic(pool, move |_tx| {
        Box::pin(async move {
            let cells: Vec<(&str, &str)> = clears
                .iter()
                .map(|(l, k)| (l.as_str(), k.as_str()))
                .collect();
            apply_clears(&p, &cells).await?;
            write_edits(&p, &writes, &updated_by).await?;
            apply_deletes(&p, &deletes).await?;
            Ok(())
        })
    })
    .await
}

/// Delete each listed key (all locales) from the override layer. Returns
/// the total override rows removed.
///
/// # Errors
/// As the ORM delete path ([`crate::sql::ExecError`]).
#[cfg(feature = "admin")]
pub async fn apply_deletes(pool: &Pool, keys: &[String]) -> Result<u64, ExecError> {
    let mut removed = 0;
    for key in keys {
        removed += delete_key(pool, key).await?;
    }
    Ok(removed)
}

/// Fetch the current override rows as `(locale, key, value)` triples for
/// [`pivot`].
///
/// # Errors
/// As the ORM fetch path ([`crate::sql::ExecError`]).
#[cfg(feature = "admin")]
pub async fn editor_rows(pool: &Pool) -> Result<Vec<(String, String, String)>, ExecError> {
    Ok(db::effective_rows(all(pool).await?))
}

// ---- admin custom-view registration (GET grid + POST save) ----------
//
// Mounts at `{admin_prefix}/rustango_translations/editor`. Inert unless
// the app registers the `Translation` model with its admin Builder.

#[cfg(feature = "admin")]
use crate::text::html_escape;

/// The table the editor writes.
#[cfg(feature = "admin")]
const TABLE: &str = db::Translation::SCHEMA.table;

/// Why this request may not write translations: the table is read-only in
/// this admin, or the user is no superuser.
#[cfg(feature = "admin")]
fn write_refused(parts: &Parts) -> Option<Response> {
    let read_only =
        AdminViewCtx::from_extensions(&parts.extensions).is_some_and(|ctx| ctx.read_only(TABLE));
    if read_only {
        let table = TABLE.to_owned();
        return Some(AdminError::ReadOnly { table }.into_response());
    }
    (!session::superuser_or_open(parts)).then(|| {
        (
            StatusCode::FORBIDDEN,
            "translations editor: editing requires a superuser",
        )
            .into_response()
    })
}

#[cfg(feature = "admin")]
async fn editor_get(pool: Pool, req: Request<Body>) -> Response {
    use axum::response::Html;
    let (parts, _) = req.into_parts();
    let action = write_refused(&parts).is_none().then_some("editor");
    match editor_rows(&pool).await {
        Ok(triples) => {
            let (locales, rows) = pivot(&triples);
            Html(render_grid(&locales, &rows, action, html_escape)).into_response()
        }
        Err(e) => ApiError::page_fault("translations editor", &e),
    }
}

#[cfg(feature = "admin")]
async fn editor_post(pool: Pool, req: Request<Body>) -> Response {
    use axum::extract::FromRequest as _;
    use axum::response::Redirect;
    let (parts, body) = req.into_parts();
    if let Some(refused) = write_refused(&parts) {
        return refused;
    }
    // Both admins put the session in extensions; the task-local is the
    // fallback. None at all means an admin mounted without auth.
    let updated_by = session::from_extensions(&parts.extensions)
        .map_or_else(|| "admin".to_owned(), |s| s.actor().as_token());
    let req = Request::from_parts(parts, body);

    // The extractor, so a large catalog is held only to the app's body limit.
    let form = match Form::<Vec<(String, String)>>::from_request(req, &()).await {
        Ok(Form(form)) => form,
        Err(refused) => return refused.into_response(),
    };

    if let Err(e) = apply_form(&pool, &form, &updated_by).await {
        return ApiError::page_fault("save translations", &e);
    }
    db::reload_after_save(&pool).await;
    Redirect::to("editor").into_response()
}

#[cfg(feature = "admin")]
async fn export_get(pool: Pool, _req: Request<Body>) -> Response {
    use axum::http::header;
    match editor_rows(&pool).await {
        Ok(triples) => (
            [(header::CONTENT_TYPE, "application/json")],
            export_json(&triples),
        )
            .into_response(),
        Err(e) => ApiError::page_fault("export translations", &e),
    }
}

#[cfg(feature = "admin")]
crate::register_admin_view!(
    "rustango_translations",
    "editor",
    Method::GET,
    "Edit translations",
    editor_get,
);

#[cfg(feature = "admin")]
crate::register_admin_view!(
    "rustango_translations",
    "editor",
    Method::POST,
    "",
    editor_post,
);

#[cfg(feature = "admin")]
crate::register_admin_view!(
    "rustango_translations",
    "export.json",
    Method::GET,
    "Export translations (JSON)",
    export_get,
);

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(all(feature = "admin", feature = "sqlite"))]
    use crate::admin::session::AdminSession;
    #[cfg(all(feature = "admin", feature = "sqlite"))]
    use crate::i18n::db;
    #[cfg(all(feature = "admin", feature = "sqlite"))]
    use crate::sql::SqlitePoolOptions;
    #[cfg(all(feature = "admin", feature = "sqlite"))]
    use axum::body::Body;
    #[cfg(all(feature = "admin", feature = "sqlite"))]
    use axum::http::{Request, StatusCode};
    #[cfg(all(feature = "admin", feature = "sqlite"))]
    use tokio::sync::Mutex;

    /// `editor_post` reloads the process-wide live translators; one test at a time.
    #[cfg(all(feature = "admin", feature = "sqlite"))]
    static EDITOR_LOCK: Mutex<()> = Mutex::const_new(());

    #[cfg(all(feature = "admin", feature = "sqlite"))]
    async fn memory_pool() -> Pool {
        let pool: Pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap()
            .into();
        db::ensure_table(&pool).await.unwrap();
        pool
    }

    /// A save reaches a registered translator without a restart.
    #[cfg(all(feature = "admin", feature = "sqlite"))]
    #[tokio::test]
    async fn a_save_reaches_the_live_translator() {
        use crate::i18n::{Locale, Translator};
        let _g = EDITOR_LOCK.lock().await;
        let pool = memory_pool().await;
        let t = std::sync::Arc::new(
            Translator::new(Locale::new("en")).add_locale(
                Locale::new("en"),
                [("greeting".to_owned(), "Helo".to_owned())]
                    .into_iter()
                    .collect(),
            ),
        );
        db::register_live_translator(&t);
        let req = Request::post("/editor")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("tr:en:greeting=Hello"))
            .unwrap();
        let res = editor_post(pool, req).await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(t.translate("en", "greeting", &[]), "Hello");
    }

    /// A failed read answers 500 without the driver's text.
    #[cfg(all(feature = "admin", feature = "sqlite"))]
    #[tokio::test]
    async fn editor_errors_hide_the_driver_text() {
        let pool = memory_pool().await;
        crate::sql::raw_execute_pool("DROP TABLE rustango_translations", Vec::new(), &pool)
            .await
            .unwrap();
        for res in [
            editor_get(pool.clone(), Request::default()).await,
            export_get(pool.clone(), Request::default()).await,
        ] {
            assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let body = axum::body::to_bytes(res.into_body(), 1 << 16)
                .await
                .unwrap();
            let body = String::from_utf8_lossy(&body);
            assert!(!body.contains("rustango_translations"), "{body}");
        }
    }

    /// A user named like an operator is recorded by id, never as the operator.
    #[cfg(all(feature = "admin", feature = "sqlite"))]
    #[tokio::test]
    async fn a_user_named_like_an_operator_is_recorded_as_a_user() {
        let _g = EDITOR_LOCK.lock().await;
        use crate::sql::FetcherPool as _;
        let pool: Pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap()
            .into();
        db::ensure_table(&pool).await.unwrap();
        let operator = AdminSession::impersonation(7).actor().as_token();
        let mut req = Request::post("/editor")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("tr:en:greeting=Hi"))
            .unwrap();
        req.extensions_mut()
            .insert(AdminSession::new(5, operator.clone(), true));
        editor_post(pool.clone(), req).await;

        let rows = crate::i18n::db::Translation::objects()
            .fetch(&pool)
            .await
            .unwrap();
        assert_eq!(rows[0].updated_by, "user:5");
        assert_ne!(rows[0].updated_by, operator);
    }

    /// With a session, only a superuser writes.
    #[cfg(all(feature = "admin", feature = "sqlite"))]
    #[tokio::test]
    async fn a_non_superuser_cannot_write_translations() {
        let _g = EDITOR_LOCK.lock().await;
        let pool: Pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap()
            .into();
        db::ensure_table(&pool).await.unwrap();
        let mut req = Request::post("/editor")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("tr:en:greeting=pwned"))
            .unwrap();
        req.extensions_mut()
            .insert(AdminSession::new(5, "u", false));
        let res = editor_post(pool.clone(), req).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert!(db::all(&pool).await.unwrap().is_empty());
    }

    fn rows() -> Vec<(String, String, String)> {
        vec![
            ("en".into(), "greeting".into(), "Hello".into()),
            ("fr".into(), "greeting".into(), "Bonjour".into()),
            ("en".into(), "bye".into(), "Bye".into()),
            // fr.bye missing → coverage gap.
        ]
    }

    #[test]
    fn pivot_groups_by_key_with_aligned_locale_columns() {
        let (locales, key_rows) = pivot(&rows());
        assert_eq!(locales, vec!["en", "fr"]);
        let greeting = key_rows.iter().find(|r| r.key == "greeting").unwrap();
        assert_eq!(
            greeting.values,
            vec![Some("Hello".into()), Some("Bonjour".into())]
        );
        let bye = key_rows.iter().find(|r| r.key == "bye").unwrap();
        assert_eq!(bye.values, vec![Some("Bye".into()), None]); // fr gap
    }

    #[test]
    fn coverage_counts_missing_per_locale() {
        let (locales, key_rows) = pivot(&rows());
        let gaps = coverage_gaps(&locales, &key_rows);
        assert_eq!(gaps, vec![("en".into(), 0), ("fr".into(), 1)]);
    }

    #[test]
    fn render_has_inputs_named_for_locale_and_key() {
        let (locales, key_rows) = pivot(&rows());
        let html = render_editor(&locales, &key_rows, "editor", |s| s.to_owned());
        assert!(
            html.contains(r#"name="tr:fr:greeting" value="Bonjour""#),
            "{html}"
        );
        assert!(
            html.contains(r#"name="tr:fr:bye" value="""#),
            "missing-value input: {html}"
        );
        assert!(html.contains("fr: 1 missing"));
    }

    #[test]
    fn parse_edits_recovers_locale_and_key() {
        let form = vec![
            ("tr:fr:greeting".into(), "Salut".into()),
            ("tr:en:bye".into(), "Goodbye".into()),
            ("csrf".into(), "token".into()), // ignored (no tr: prefix)
            ("tr:bad".into(), "x".into()),   // ignored (no second colon)
        ];
        let edits = parse_edits(&form);
        assert_eq!(
            edits,
            vec![
                ("fr".into(), "greeting".into(), "Salut".into()),
                ("en".into(), "bye".into(), "Goodbye".into()),
            ]
        );
    }

    #[test]
    fn changed_edits_skip_empty_and_unchanged_cells() {
        let t = |l: &str, k: &str, v: &str| (l.to_owned(), k.to_owned(), v.to_owned());
        let current = vec![t("en", "greet", "Hi"), t("fr", "bye", "Salut")];
        let edits = vec![
            t("en", "greet", "Hi"),      // unchanged
            t("fr", "greet", ""),        // untouched gap
            t("fr", "bye", "Au revoir"), // changed
            t("de", "greet", "Hallo"),   // new
        ];
        assert_eq!(changed_edits(&current, &edits), vec![&edits[2], &edits[3]]);
    }

    #[test]
    fn parse_edits_handles_keys_with_dots_and_underscores() {
        let form = vec![("tr:en:nav.home_link".into(), "Home".into())];
        assert_eq!(
            parse_edits(&form),
            vec![("en".into(), "nav.home_link".into(), "Home".into())]
        );
    }

    #[test]
    fn render_includes_delete_export_and_add_key_controls() {
        let (locales, key_rows) = pivot(&rows());
        let html = render_editor(&locales, &key_rows, "editor", |s| s.to_owned());
        assert!(
            html.contains(r#"href="export.json""#),
            "export link: {html}"
        );
        assert!(
            html.contains(r#"name="delkey:greeting""#),
            "per-row delete: {html}"
        );
        assert!(html.contains(r#"name="newkey""#), "add-key field: {html}");
        assert!(
            html.contains(r#"name="newval:fr""#),
            "add-key per-locale: {html}"
        );
    }

    #[test]
    fn parse_new_key_builds_edits_for_nonempty_values_only() {
        let form = vec![
            ("newkey".into(), " farewell ".into()), // trimmed
            ("newval:en".into(), "Goodbye".into()),
            ("newval:fr".into(), String::new()), // empty → skipped
            ("tr:en:greeting".into(), "Hi".into()), // not a newval
        ];
        assert_eq!(
            parse_new_key(&form),
            vec![("en".into(), "farewell".into(), "Goodbye".into())]
        );
    }

    #[test]
    fn parse_new_key_empty_key_yields_nothing() {
        let form = vec![
            ("newkey".into(), "   ".into()),
            ("newval:en".into(), "x".into()),
        ];
        assert!(parse_new_key(&form).is_empty());
    }

    #[test]
    fn parse_deletes_collects_checked_keys() {
        let form = vec![
            ("delkey:greeting".into(), "on".into()),
            ("delkey:nav.home".into(), "on".into()),
            ("tr:en:bye".into(), "Bye".into()), // ignored
        ];
        assert_eq!(parse_deletes(&form), vec!["greeting", "nav.home"]);
    }

    #[test]
    fn export_json_is_locale_keyed_and_sorted() {
        let json = export_json(&rows());
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["en"]["greeting"], "Hello");
        assert_eq!(v["fr"]["greeting"], "Bonjour");
        assert_eq!(v["en"]["bye"], "Bye");
        assert!(v["fr"].get("bye").is_none(), "fr.bye absent (coverage gap)");
    }
}
