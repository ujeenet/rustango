//! The model shortcuts live on prelude traits: a field or user method of
//! the same name compiles and wins, the shortcut stays reachable, and the
//! per-model bodies (audit, generated helpers) still run behind the trait.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use rustango::orm::audit::{self, AuditLog};
use rustango::prelude::*;
use rustango::sql::{DialectKind, Pool};
use rustango::tri_dialect_test;

/// Fields named like shortcuts: the column wins `Tally::count`.
#[derive(Model, Debug, Clone)]
#[rustango(table = "shortcuts_tally", app = "shortcuts")]
pub struct Tally {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub count: i64,
    pub exists: bool,
    #[rustango(max_length = 32)]
    pub query: String,
}

/// `Ord` brings `max` / `min`; no shortcut of that name may clash.
#[derive(Model, Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[rustango(table = "shortcuts_rank", app = "shortcuts")]
pub struct Rank {
    #[rustango(primary_key)]
    pub id: i64,
    pub score: i64,
}

/// A user `find` shadows only direct calls.
#[derive(Model, Debug, Clone)]
#[rustango(table = "shortcuts_note", app = "shortcuts")]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub body: String,
}

impl Note {
    pub fn find(label: &str) -> String {
        format!("mine:{label}")
    }
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "shortcuts_audited",
    app = "shortcuts",
    audit(track = "code, qty")
)]
pub struct Audited {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 16, unique)]
    pub code: String,
    pub qty: i64,
}

const AUDITED: &str = "shortcuts_audited";

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Tally>(pool).await;
    rustango::testkit::matrix::fresh_table::<Rank>(pool).await;
    rustango::testkit::matrix::fresh_table::<Note>(pool).await;
    rustango::testkit::matrix::fresh_table::<Audited>(pool).await;
    audit::ensure_table(pool).await.expect("audit table");
    AuditLog::delete_where("entity_table", AUDITED, pool)
        .await
        .expect("clear audit rows");
}

async fn audit_rows(pool: &Pool, operation: &str) -> i64 {
    AuditLog::objects()
        .filter("entity_table", AUDITED)
        .filter("operation", operation)
        .count(pool)
        .await
        .expect("count audit rows")
}

/// `count` / `exists` / `query` fields are columns; the shortcuts answer
/// fully qualified.
async fn shortcut_named_fields_keep_both(pool: &Pool) {
    for (count, exists) in [(1, true), (5, false)] {
        let mut row = Tally {
            id: Auto::default(),
            count,
            exists,
            query: "q".into(),
        };
        row.insert(pool).await.expect("insert");
    }
    assert_eq!(<Tally as ModelShortcuts>::count(pool).await.unwrap(), 2);
    assert!(<Tally as ModelShortcuts>::exists(pool).await.unwrap());
    let big = Tally::objects()
        .where_(Tally::count.gt(2_i64))
        .where_(Tally::exists.eq(false))
        .where_(Tally::query.eq("q"))
        .fetch(pool)
        .await
        .expect("filter on the columns");
    assert_eq!(big.len(), 1);
    assert_eq!(big[0].count, 5);
}

/// `Rank::max` is `Ord::max`, not an ambiguous shortcut.
async fn ord_model_max_is_ord(pool: &Pool) {
    for (id, score) in [(1, 3), (2, 9)] {
        Rank { id, score }.insert(pool).await.expect("insert");
    }
    let mut found = Rank::all(pool).await.expect("all");
    found.sort_by_key(|r| r.score);
    let hi = Rank::max(found[0].clone(), found[1].clone());
    assert_eq!(hi.score, 9);
    assert_eq!(Rank::min(found[0].clone(), found[1].clone()).score, 3);
}

/// The user's `find` takes direct calls; `find_or_fail`, `find_or` and the
/// generated `find_or_insert` still look up by primary key.
async fn user_find_leaves_find_or_fail_alone(pool: &Pool) {
    assert_eq!(Note::find("x"), "mine:x");
    let mut note = Note {
        id: Auto::default(),
        body: "hello".into(),
    };
    note.insert(pool).await.expect("insert");
    let pk = note.id.get().copied().expect("pk read back");
    let got = Note::find_or_fail(pk, pool).await.expect("by pk");
    assert_eq!(got.body, "hello");
    assert_eq!(
        <Note as PkShortcuts>::find(pk, pool)
            .await
            .unwrap()
            .map(|n| n.body),
        Some("hello".to_string())
    );
    let fallback = Note::find_or(pk + 100, pool, || Note {
        id: Auto::default(),
        body: "fallback".into(),
    })
    .await
    .unwrap();
    assert_eq!(fallback.body, "fallback");
    let (existing, found) = Note::find_or_insert(pk, pool, || Note {
        id: Auto::default(),
        body: "new".into(),
    })
    .await
    .unwrap();
    assert!(found);
    assert_eq!(existing.body, "hello");
    assert_eq!(Note::count(pool).await.unwrap(), 1);
}

/// `bulk_insert`, `bulk_upsert` and `upsert` on an audited model still write
/// their audit rows through the trait; MySQL, with no RETURNING, refuses them.
async fn audited_bulk_writes_audit_through_the_trait(pool: &Pool) {
    let mysql = pool.dialect().kind() == DialectKind::Mysql;
    let mut rows = vec![
        Audited {
            id: Auto::default(),
            code: "a".into(),
            qty: 1,
        },
        Audited {
            id: Auto::default(),
            code: "b".into(),
            qty: 2,
        },
    ];
    let res = <Audited as ModelShortcuts>::bulk_insert(&mut rows, pool).await;
    if mysql {
        assert!(
            matches!(res, Err(rustango::sql::ExecError::AuditUnsupported { .. })),
            "{res:?}"
        );
    } else {
        res.expect("bulk insert");
        assert_eq!(audit_rows(pool, "create").await, 2);
        let changed = [Audited {
            id: Auto::default(),
            code: "a".into(),
            qty: 10,
        }];
        Audited::bulk_upsert(&changed, &["code"], &["qty"], pool)
            .await
            .expect("bulk upsert");
        assert_eq!(audit_rows(pool, "update").await, 1);
    }
    let before = audit_rows(pool, "create").await;
    let mut one = Audited {
        id: Auto::default(),
        code: "c".into(),
        qty: 3,
    };
    let res = one.upsert(pool).await;
    if mysql {
        assert!(
            matches!(res, Err(rustango::sql::ExecError::AuditUnsupported { .. })),
            "{res:?}"
        );
    } else {
        res.expect("upsert");
        assert_eq!(audit_rows(pool, "create").await, before + 1);
    }
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        shortcut_named_fields_keep_both,
        ord_model_max_is_ord,
        user_find_leaves_find_or_fail_alone,
        audited_bulk_writes_audit_through_the_trait,
    ],
}
