//! The translations editor on all three backends: emptying one locale's
//! cell removes that override only.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "admin",
    feature = "testkit"
))]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt as _;
use rustango::admin::Builder;
use rustango::i18n::admin::{apply_edits, apply_form, editor_rows};
use rustango::i18n::db::{all, ensure_table};
use rustango::i18n::{db, Locale, Translator};
use rustango::prelude::*;
use rustango::sql::{DialectKind, Pool};
use rustango::testkit::matrix;
use rustango::{sql, tri_dialect_test};
use std::sync::Arc;
use tower::ServiceExt as _;

/// A table whose FK pins a translation row, so deleting that row fails.
const PIN: &str = "i18n_editor_pin";

async fn setup(pool: &Pool) {
    matrix::drop_table(pool, PIN).await;
    matrix::drop_table(pool, "rustango_translations").await;
    ensure_table(pool).await.expect("ensure_table");
}

fn edit(locale: &str, key: &str, value: &str) -> (String, String, String) {
    (locale.to_owned(), key.to_owned(), value.to_owned())
}

/// A grid cell as posted: its value and the value the page showed.
fn cell(locale: &str, key: &str, value: &str, shown: &str) -> [(String, String); 2] {
    [
        (format!("tr:{locale}:{key}"), value.to_owned()),
        (format!("orig:{locale}:{key}"), shown.to_owned()),
    ]
}

/// An emptied cell was skipped, so the override could not be removed.
async fn emptied_cell_drops_that_locales_override(pool: &Pool) {
    let seed = [edit("en", "greet", "Hello"), edit("fr", "greet", "Salut")];
    apply_edits(pool, &seed, "alice").await.expect("seed");
    // en untouched, fr emptied, and an untouched blank de gap.
    let form: Vec<_> = [
        cell("en", "greet", "Hello", "Hello"),
        cell("fr", "greet", "", "Salut"),
        cell("de", "greet", "", ""),
    ]
    .concat();
    apply_form(pool, &form, "bob").await.expect("save");
    assert_eq!(
        editor_rows(pool).await.expect("rows"),
        [edit("en", "greet", "Hello")]
    );
}

/// A gap filled after the page loaded was shown blank: a stale save keeps it.
async fn stale_blank_keeps_an_override_filled_meanwhile(pool: &Pool) {
    let seed = [edit("en", "greet", "Hello")];
    apply_edits(pool, &seed, "alice").await.expect("seed");
    // The page loads with fr blank; then another superuser fills fr.
    apply_edits(pool, &[edit("fr", "greet", "Salut")], "carol")
        .await
        .expect("fill");
    let form: Vec<_> = [
        cell("en", "greet", "Hello", "Hello"),
        cell("fr", "greet", "", ""),
    ]
    .concat();
    apply_form(pool, &form, "bob").await.expect("save");
    let mut rows = editor_rows(pool).await.expect("rows");
    rows.sort();
    assert_eq!(
        rows,
        [edit("en", "greet", "Hello"), edit("fr", "greet", "Salut")]
    );
}

/// Keys differing only in case or accents are two overrides, as on PG/SQLite.
async fn keys_compare_case_sensitively(pool: &Pool) {
    use rustango::i18n::db::upsert;
    for key in ["Key", "key", "kéy"] {
        upsert(pool, "en", key, key, "alice")
            .await
            .unwrap_or_else(|e| panic!("{key}: {e}"));
    }
    let mut keys: Vec<String> = all(pool)
        .await
        .expect("rows")
        .into_iter()
        .map(|t| t.key)
        .collect();
    keys.sort();
    assert_eq!(keys, ["Key", "key", "kéy"]);
}

/// MySQL: a table an older release made under a `_ci` collation is moved.
async fn an_older_case_insensitive_table_is_upgraded(pool: &Pool) {
    if pool.dialect().kind() != DialectKind::Mysql {
        return;
    }
    let old = "ALTER TABLE `rustango_translations` MODIFY COLUMN `key` VARCHAR(200) \
               CHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci NOT NULL";
    sql::raw_execute_pool(old, Vec::new(), pool)
        .await
        .expect("old collation");
    ensure_table(pool).await.expect("upgrade");
    keys_compare_case_sensitively(pool).await;
}

/// The `key` column's collation, MySQL only.
async fn key_collation(pool: &Pool) -> String {
    let sql = "SELECT CAST(COLLATION_NAME AS CHAR) FROM information_schema.COLUMNS \
               WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'rustango_translations' \
               AND COLUMN_NAME = 'key'";
    let rows: Vec<(String,)> = sql::raw_query_pool(sql, Vec::new(), pool)
        .await
        .expect("collation");
    rows.into_iter().next().expect("key column").0
}

/// MySQL: a user without ALTER keeps the old `_ci` table and is not refused;
/// the pool does not retry, a new one does.
async fn a_refused_upgrade_only_warns(pool: &Pool) {
    use rustango::sql::raw_execute_pool as exec;
    if pool.dialect().kind() != DialectKind::Mysql {
        return;
    }
    let old = "ALTER TABLE `rustango_translations` MODIFY COLUMN `key` VARCHAR(200) \
               CHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci NOT NULL";
    exec(old, Vec::new(), pool).await.expect("old collation");
    let db: Vec<(String,)> = sql::raw_query_pool("SELECT DATABASE()", Vec::new(), pool)
        .await
        .expect("db name");
    let db = &db[0].0;
    for sql in [
        "DROP USER IF EXISTS 'rg_noalter'@'%'".to_owned(),
        "CREATE USER 'rg_noalter'@'%' IDENTIFIED BY 'noalter'".to_owned(),
        format!("GRANT SELECT, INSERT, UPDATE, DELETE, CREATE ON `{db}`.* TO 'rg_noalter'@'%'"),
    ] {
        exec(&sql, Vec::new(), pool).await.expect(&sql);
    }
    // The slot database under nextest, the one `db` names.
    let url = rustango::testkit::matrix::Backend::MySql
        .url()
        .expect("mysql url");
    let (scheme, rest) = url.split_once("://").expect("scheme");
    let host = rest.rsplit_once('@').map_or(rest, |(_, h)| h);
    let url = format!("{scheme}://rg_noalter:noalter@{host}");
    let limited = Pool::connect(&url).await.expect("limited pool");

    ensure_table(&limited)
        .await
        .expect("refused ALTER only warns");
    assert!(key_collation(pool).await.ends_with("_ci"));

    // A table-level grant applies at once; the refused pool still skips.
    let grant = format!("GRANT ALTER ON `{db}`.`rustango_translations` TO 'rg_noalter'@'%'");
    exec(&grant, Vec::new(), pool).await.expect("grant alter");
    ensure_table(&limited).await.expect("second ensure");
    assert!(key_collation(pool).await.ends_with("_ci"), "retried");

    let fresh = Pool::connect(&url).await.expect("fresh pool");
    ensure_table(&fresh).await.expect("fresh ensure");
    assert!(key_collation(pool).await.ends_with("_cs"));
    exec("DROP USER 'rg_noalter'@'%'", Vec::new(), pool)
        .await
        .expect("drop user");
}

/// A catalog key longer than the column is skipped: the rest still seed,
/// and an editor save with it writes its other rows.
async fn a_long_key_does_not_fail_the_rest(pool: &Pool) {
    use rustango::i18n::db::seed_from_translator;
    let long = "x".repeat(366);
    let t = Translator::new(Locale::new("en"));
    let catalog = [("short", "court"), (long.as_str(), "long fr")]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    t.insert_locale(Locale::new("fr"), catalog);
    seed_from_translator(pool, &t).await.expect("seed");
    let keys: Vec<String> = all(pool)
        .await
        .expect("rows")
        .into_iter()
        .map(|r| r.key)
        .collect();
    assert_eq!(keys, ["short"]);
    let form: Vec<_> = [
        cell("fr", "short", "bref", "court"),
        cell("fr", &long, "autre", "long fr"),
    ]
    .concat();
    apply_form(pool, &form, "bob").await.expect("save");
    assert_eq!(
        editor_rows(pool).await.expect("rows"),
        [edit("fr", "short", "bref")]
    );
}

/// A save that fails part-way writes nothing: the cleared cell comes back.
async fn a_failed_save_writes_nothing(pool: &Pool) {
    let seed = [edit("en", "greet", "Hello"), edit("fr", "greet", "Salut")];
    apply_edits(pool, &seed, "alice").await.expect("seed");
    // fr is cleared first; the en edit then fails on an over-long `updated_by`.
    let form: Vec<_> = [
        cell("en", "greet", "Hi", "Hello"),
        cell("fr", "greet", "", "Salut"),
    ]
    .concat();
    apply_form(pool, &form, &"b".repeat(201))
        .await
        .expect_err("updated_by is over 200 chars");
    let mut rows = editor_rows(pool).await.expect("rows");
    rows.sort();
    assert_eq!(rows, seed);
}

/// A cell the save clears and re-enters under the new key keeps its value.
async fn a_cleared_cell_entered_again_is_kept(pool: &Pool) {
    let seed = [edit("fr", "greet", "Salut")];
    apply_edits(pool, &seed, "alice").await.expect("seed");
    let mut form: Vec<_> = cell("fr", "greet", "", "Salut").to_vec();
    form.push(("newkey".to_owned(), "greet".to_owned()));
    form.push(("newval:fr".to_owned(), "Salut".to_owned()));
    apply_form(pool, &form, "bob").await.expect("save");
    assert_eq!(editor_rows(pool).await.expect("rows"), seed);
}

/// A database error part-way rolls back the writes before it.
async fn a_database_error_rolls_the_save_back(pool: &Pool) {
    use rustango::sql::raw_execute_pool as exec;
    let seed = [edit("en", "greet", "Hello"), edit("fr", "greet", "Salut")];
    apply_edits(pool, &seed, "alice").await.expect("seed");
    let fr = all(pool)
        .await
        .expect("rows")
        .into_iter()
        .find(|t| t.locale == "fr")
        .and_then(|t| t.id.get().copied())
        .expect("fr id");
    let ddl = format!(
        "CREATE TABLE {PIN} (id BIGINT PRIMARY KEY, tr_id BIGINT NOT NULL, \
         FOREIGN KEY (tr_id) REFERENCES rustango_translations (id))"
    );
    exec(&ddl, Vec::new(), pool).await.expect("pin table");
    let pin = format!("INSERT INTO {PIN} (id, tr_id) VALUES (1, {fr})");
    exec(&pin, Vec::new(), pool).await.expect("pin fr");
    // en is cleared first; deleting the key then fails on the pinned fr row.
    let mut form: Vec<_> = cell("en", "greet", "", "Hello").to_vec();
    form.push(("delkey:greet".to_owned(), "on".to_owned()));
    apply_form(pool, &form, "bob")
        .await
        .expect_err("the FK refuses the delete");
    let mut rows = editor_rows(pool).await.expect("rows");
    rows.sort();
    assert_eq!(rows, seed);
}

/// `pt-BR` and `pt-br` are one locale: one editor column, the newest row wins,
/// an edit or a delete reaches every spelling.
async fn locale_spellings_are_one_locale(pool: &Pool) {
    use rustango::i18n::db::delete_override;
    use rustango::i18n::db::Translation;
    use rustango::sql::Auto;
    // A seeded file row, then an operator's `pt-BR` row added in the admin form.
    apply_edits(pool, &[edit("pt-br", "greet", "Oi")], "seed")
        .await
        .expect("seed");
    let row = |value: &str| Translation {
        id: Auto::Unset,
        locale: "pt-BR".to_owned(),
        key: "greet".to_owned(),
        value: value.to_owned(),
        updated_by: String::new(),
        created_at: Auto::Unset,
        updated_at: Auto::Unset,
    };
    Translation::bulk_insert_or_ignore(&[row("Olá")], pool)
        .await
        .expect("legacy row");
    assert_eq!(
        editor_rows(pool).await.expect("rows"),
        [edit("pt-br", "greet", "Olá")],
        "one column, the newest row"
    );
    let t = Translator::new(Locale::new("en"));
    db::refresh_overrides(&t, pool).await.expect("refresh");
    assert_eq!(t.gettext("pt-BR", "greet"), "Olá");
    // An edit lands on the one row.
    apply_edits(pool, &[edit("pt-br", "greet", "Tchau")], "bob")
        .await
        .expect("edit");
    let rows = all(pool).await.expect("rows");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].locale.as_str(), rows[0].value.as_str()),
        ("pt-br", "Tchau")
    );
    // A delete reaches a leftover spelling too.
    Translation::bulk_insert_or_ignore(&[row("Olá")], pool)
        .await
        .expect("legacy row");
    delete_override(pool, "pt-br", "greet")
        .await
        .expect("delete");
    assert!(all(pool).await.expect("rows").is_empty());
}

/// The admin's add form takes a translation without "Updated by".
async fn the_add_form_leaves_updated_by_optional(pool: &Pool) {
    use axum::http::header;
    let app = || {
        Builder::new(pool.clone())
            .admin_prefix("")
            .registry_mode()
            .build()
    };
    let res = app()
        .oneshot(
            Request::get("/rustango_translations/new")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let html = String::from_utf8_lossy(&bytes);
    let at = html.find(r#"name="updated_by""#).expect("updated_by input");
    let tag = &html[html[..at].rfind('<').unwrap()..at + html[at..].find('>').unwrap()];
    assert!(!tag.contains(" required"), "{tag}");
    let res = app()
        .oneshot(
            Request::post("/rustango_translations")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("locale=de&key=greet&value=Hallo&updated_by="))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    assert!(
        status.is_redirection(),
        "{status}: {}",
        String::from_utf8_lossy(&bytes)
    );
    let rows = db::all(pool).await.expect("rows");
    assert_eq!(rows.len(), 1, "{rows:?}");
}

/// A cell posted back as shown keeps what someone else wrote meanwhile, and
/// line breaks as a browser sends them are no change.
async fn an_untouched_cell_is_not_written(pool: &Pool) {
    let text = "a\nb";
    apply_edits(
        pool,
        &[edit("en", "greet", "Hello"), edit("en", "body", text)],
        "alice",
    )
    .await
    .expect("seed");
    apply_edits(pool, &[edit("en", "greet", "Hi there")], "carol")
        .await
        .expect("meanwhile");
    let form: Vec<_> = [
        cell("en", "greet", "Hello", "Hello"),
        cell("en", "body", "a\r\nb", text),
    ]
    .concat();
    apply_form(pool, &form, "bob").await.expect("save");
    let mut rows = editor_rows(pool).await.expect("rows");
    rows.sort();
    assert_eq!(
        rows,
        [edit("en", "body", text), edit("en", "greet", "Hi there")]
    );

    // An edited cell is saved with LF, and the page shows it whole.
    apply_form(pool, &cell("en", "body", "a\r\nc", text), "bob")
        .await
        .expect("save");
    let rows = editor_rows(pool).await.expect("rows");
    assert!(rows.contains(&edit("en", "body", "a\nc")), "{rows:?}");
}

/// A long catalog posts more than one MiB.
async fn a_large_form_is_saved(pool: &Pool) {
    let app = Builder::new(pool.clone())
        .admin_prefix("")
        .registry_mode()
        .build();
    let filler = "x".repeat(1 << 20);
    let body = format!("tr%3Aen%3Agreet=Hello&orig%3Aen%3Aother={filler}");
    let req = Request::post("/rustango_translations/editor")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    let status = app.oneshot(req).await.unwrap().status();
    assert!(status.is_redirection(), "{status}");
    let rows = editor_rows(pool).await.expect("rows");
    assert_eq!(rows, [edit("en", "greet", "Hello")]);
}

/// A row saved or deleted on its own page reaches the running app too.
async fn a_row_page_save_reaches_the_live_translator(pool: &Pool) {
    let t = Arc::new(Translator::new(Locale::new("en")));
    db::register_live_translator(&t);
    let post = |uri: String, form: &'static str| async move {
        let app = Builder::new(pool.clone())
            .admin_prefix("")
            .registry_mode()
            .build();
        let req = Request::post(uri)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(form))
            .unwrap();
        let status = app.oneshot(req).await.unwrap().status();
        assert!(status.is_redirection(), "{form}: {status}");
    };
    let table = "/rustango_translations";
    post(
        table.to_owned(),
        "locale=de&key=greet&value=Hallo&updated_by=",
    )
    .await;
    assert_eq!(t.gettext("de", "greet"), "Hallo");
    let id = all(pool).await.expect("rows")[0].id;
    let id = id.get().expect("pk");
    let form = "locale=de&key=greet&value=Moin&updated_by=";
    post(format!("{table}/{id}"), form).await;
    assert_eq!(t.gettext("de", "greet"), "Moin");
    post(format!("{table}/{id}/delete"), "").await;
    assert_eq!(t.gettext("de", "greet"), "greet");
}

/// Where the table is read-only the grid has no form, and a post is refused.
async fn a_read_only_table_is_shown_not_edited(pool: &Pool) {
    let seed = [edit("en", "greet", "Hello <b>")];
    apply_edits(pool, &seed, "alice").await.expect("seed");
    let app = || {
        Builder::new(pool.clone())
            .admin_prefix("")
            .registry_mode()
            .read_only(["rustango_translations"])
            .build()
    };
    let uri = "/rustango_translations/editor";
    let page = Request::get(uri).body(Body::empty()).unwrap();
    let res = app().oneshot(page).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let html = String::from_utf8_lossy(&bytes);
    assert!(html.contains("Hello &lt;b&gt;"), "{html}");
    assert!(!html.contains("tr:en:greet"), "{html}");
    let save = Request::post(uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("tr%3Aen%3Agreet=Hi&orig%3Aen%3Agreet=Hello"))
        .unwrap();
    let res = app().oneshot(save).await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert_eq!(editor_rows(pool).await.expect("rows"), seed);
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        an_untouched_cell_is_not_written,
        a_large_form_is_saved,
        the_add_form_leaves_updated_by_optional,
        emptied_cell_drops_that_locales_override,
        stale_blank_keeps_an_override_filled_meanwhile,
        keys_compare_case_sensitively,
        an_older_case_insensitive_table_is_upgraded,
        a_refused_upgrade_only_warns,
        a_long_key_does_not_fail_the_rest,
        a_failed_save_writes_nothing,
        a_cleared_cell_entered_again_is_kept,
        a_database_error_rolls_the_save_back,
        locale_spellings_are_one_locale,
        a_row_page_save_reaches_the_live_translator,
        a_read_only_table_is_shown_not_edited,
    ],
}
