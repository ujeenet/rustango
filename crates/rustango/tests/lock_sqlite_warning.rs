#![cfg(all(feature = "sqlite", feature = "runtime"))]
//! `.select_for_update()` / `.skip_locked()` / `.nowait()` on SQLite —
//! Pins that the writer emits a `tracing::warn!`
//! when a queryset with a `LockMode` compiles against SQLite, and
//! that `.silent_on_sqlite()` suppresses it.
//!
//! Uses `tracing::subscriber::with_default` + a `tracing-subscriber`
//! buffered writer to capture warning output. Skips silently if
//! `tracing-subscriber` isn't reachable (it's a transitive dep via
//! the `runtime` feature, present in all-features CI).

use rustango::query::QuerySet;
use rustango::sql::{Dialect, Sqlite};
use rustango::testkit::CaptureWriter;
use rustango::Model;

#[derive(Model, Debug, Clone)]
#[rustango(table = "lock_warn_job")]
#[allow(dead_code)]
pub struct Job {
    #[rustango(primary_key)]
    id: i64,
    #[rustango(max_length = 20)]
    status: String,
}

fn compile_with_capture<F: FnOnce()>(f: F) -> String {
    let buf: CaptureWriter = CaptureWriter::default();
    let buf_clone = buf.clone();
    // `with_ansi(false)`: enabling the `ansi` feature made
    // `fmt` colour by default, and escape codes land *between* the
    // characters a substring assertion looks for — `tenant=acme`
    // becomes `\x1b[3mtenant\x1b[0m\x1b[2m=\x1b[0macme`. A test that
    // reads rendered output must ask for plain text.
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || buf_clone.clone())
        .with_max_level(tracing::Level::WARN)
        .with_target(true)
        .finish();
    tracing::subscriber::with_default(subscriber, f);
    buf.contents()
}

#[test]
fn select_for_update_against_sqlite_emits_warning() {
    let captured = compile_with_capture(|| {
        let qs = QuerySet::<Job>::default().select_for_update();
        let q = qs.compile().unwrap();
        // Compiling the SQL is what triggers the warning (via
        // write_lock_clause inside the writer).
        let _stmt = Sqlite.compile_select(&q).unwrap();
    });
    assert!(
        captured.contains("select_for_update modifier dropped"),
        "expected SQLite-no-locking warning in captured output, got:\n{captured}"
    );
    assert!(
        captured.contains("rustango::sql::lock"),
        "expected `rustango::sql::lock` target in captured output, got:\n{captured}"
    );
}

#[test]
fn for_share_against_sqlite_names_itself() {
    let captured = compile_with_capture(|| {
        let q = QuerySet::<Job>::default().for_share().compile().unwrap();
        assert!(!Sqlite.compile_select(&q).unwrap().sql.contains("SHARE"));
    });
    assert!(
        captured.contains("for_share modifier dropped"),
        "{captured}"
    );
}

#[test]
fn skip_locked_warning_includes_modifier_fields() {
    let captured = compile_with_capture(|| {
        let qs = QuerySet::<Job>::default().select_for_update().skip_locked();
        let q = qs.compile().unwrap();
        let _stmt = Sqlite.compile_select(&q).unwrap();
    });
    assert!(captured.contains("skip_locked=true"));
}

#[test]
fn silent_on_sqlite_suppresses_warning() {
    let captured = compile_with_capture(|| {
        let qs = QuerySet::<Job>::default()
            .select_for_update()
            .silent_on_sqlite();
        let q = qs.compile().unwrap();
        let _stmt = Sqlite.compile_select(&q).unwrap();
    });
    assert!(
        !captured.contains("select_for_update modifier dropped"),
        "silent_on_sqlite must suppress the warning, but got:\n{captured}"
    );
}

#[test]
fn no_lock_mode_no_warning() {
    let captured = compile_with_capture(|| {
        let qs = QuerySet::<Job>::default();
        let q = qs.compile().unwrap();
        let _stmt = Sqlite.compile_select(&q).unwrap();
    });
    assert!(
        captured.is_empty() || !captured.contains("select_for_update"),
        "no LockMode means no warning, but got:\n{captured}"
    );
}
