//! The migrate runner's lock, its refusals, generated names and the FKs a
//! key change must move, on every backend.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use rustango::core::Model as _;
use rustango::migrate::callbacks::MigrationCallbackFut;
use rustango::migrate::{
    file, make_migrations_from, migrate_with_ledger, unapply_with_ledger, CallbackOp, DataOp,
    Migration, Operation, SchemaChange,
};
use rustango::sql::{raw_execute_pool, Pool};
use rustango::testkit::matrix::{drop_table, fresh_table, Backend};
use rustango::{tri_dialect_test, Model};
use serde_json::{json, Value};

async fn no_setup(_pool: &Pool) {}

/// Two composite indexes whose derived names share their first 63 bytes,
/// and a field index whose derived name is longer than MySQL's 64.
#[derive(Model, Debug, Clone)]
#[rustango(table = "mr_subscription_notification_preference_entries")]
#[rustango(index("primary_contact_email_address, secondary_a"))]
#[rustango(index("primary_contact_email_address, secondary_b"))]
#[allow(dead_code)]
pub struct LongIdx {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(index, max_length = 40)]
    pub primary_contact_email_address: String,
    #[rustango(max_length = 10)]
    pub secondary_a: String,
    #[rustango(max_length = 10)]
    pub secondary_b: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "mr_ck_a")]
#[rustango(check(name = "mr_ck_positive", expr = "n >= 0"))]
#[allow(dead_code)]
pub struct CkA {
    #[rustango(primary_key)]
    pub id: i64,
    pub n: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "mr_ck_b")]
#[rustango(check(name = "mr_ck_positive", expr = "n >= 0"))]
#[allow(dead_code)]
pub struct CkB {
    #[rustango(primary_key)]
    pub id: i64,
    pub n: i64,
}

#[test]
fn derived_index_names_fit_and_differ() {
    let names: Vec<&str> = LongIdx::SCHEMA.indexes.iter().map(|i| i.name).collect();
    assert_eq!(names.len(), 3, "{names:?}");
    for n in &names {
        assert!(n.len() <= 63, "`{n}` is {} bytes", n.len());
    }
    let mut unique = names.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), names.len(), "{names:?}");
}

/// The snapshot keys CHECKs by name, so it could keep only one of the two
/// tables' CHECKs: makemigrations refuses, naming both models.
#[test]
fn check_name_on_two_tables_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let e = rustango::migrate::make_migrations(dir.path(), None).expect_err("refused");
    match &e {
        rustango::migrate::MigrateError::NameClash { kind, name, .. } => {
            assert_eq!((*kind, name.as_str()), ("CHECK", "mr_ck_positive"));
        }
        other => panic!("expected NameClash, got {other:?}"),
    }
    let msg = e.to_string();
    assert!(
        msg.contains("CkA (mr_ck_a)") && msg.contains("CkB (mr_ck_b)"),
        "{msg}"
    );
}

/// The model's indexes create on every backend.
async fn long_index_names_apply(pool: &Pool) {
    fresh_table::<LongIdx>(pool).await;
    drop_table(pool, LongIdx::SCHEMA.table).await;
}

/// Widening a PK that another table's FK references, with the FK column.
async fn referenced_key_widens(pool: &Pool) {
    let (a, b) = ("mr_wk_author", "mr_wk_book");
    let ledger = "mr_wk_ledger";
    let dir = fresh(pool, &[b, a], ledger).await;
    let with = |ty: &str| {
        let key = |name: &str, fk: Option<&str>| {
            let mut f = json!({"name": name, "column": name, "ty": ty,
                "nullable": false, "primary_key": fk.is_none()});
            if let Some(to) = fk {
                f["fk"] = json!({"kind": "fk", "to": to, "on": "id", "on_delete": "CASCADE"});
            }
            f
        };
        let book_id = json!({"name": "id", "column": "id", "ty": "i64",
            "nullable": false, "primary_key": true});
        snap(vec![
            table(a, vec![key("id", None)]),
            table(b, vec![book_id, key("author_id", Some(a))]),
        ])
    };
    let step = |ty: &str| {
        make_migrations_from(dir.path(), &with(ty), None)
            .expect("makemigrations")
            .expect("a migration")
    };
    step("i32");
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect("initial");
    let widen = step("i64");
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("widening on {}: {e}", pool.dialect().name()));
    let d = pool.dialect();
    let (qa, qb) = (d.quote_ident(a), d.quote_ident(b));
    exec(pool, &format!("INSERT INTO {qa} (id) VALUES (3000000000)"))
        .await
        .expect("the PK is BIGINT");
    exec(
        pool,
        &format!("INSERT INTO {qb} (id, author_id) VALUES (1, 3000000000)"),
    )
    .await
    .expect("the FK column is BIGINT");
    assert!(
        exec(
            pool,
            &format!("INSERT INTO {qb} (id, author_id) VALUES (2, 7)")
        )
        .await
        .is_err(),
        "the FK is back on {}",
        d.name()
    );
    exec(pool, &format!("DELETE FROM {qb}")).await.unwrap();
    exec(pool, &format!("DELETE FROM {qa}")).await.unwrap();
    unapply_with_ledger(pool, dir.path(), &widen.name, ledger)
        .await
        .unwrap_or_else(|e| panic!("narrowing on {}: {e}", d.name()));
    for t in [b, a, ledger] {
        drop_table(pool, t).await;
    }
}

/// Widening a key that a composite FK references, with its FK column.
async fn composite_referenced_key_widens(pool: &Pool) {
    let (a, b) = ("mr_wc_author", "mr_wc_book");
    let ledger = "mr_wc_ledger";
    let dir = fresh(pool, &[b, a], ledger).await;
    let with = |ty: &str| {
        let f = |name: &str, ty: &str, pk: bool| json!({"name": name, "column": name, "ty": ty, "nullable": false, "primary_key": pk});
        let mut book = table(
            b,
            vec![
                f("id", "i64", true),
                f("author_id", ty, false),
                f("region", "i64", false),
            ],
        );
        book["composite_fks"] = json!([{"name": "author", "to": a,
            "from": ["author_id", "region"], "on": ["id", "region"]}]);
        let mut s = json!({"tables": [
            table(a, vec![f("id", ty, true), f("region", "i64", false)]),
            book,
        ]});
        s["indexes"] = json!([{"name": "mr_wc_author_key", "table": a,
            "columns": ["id", "region"], "unique": true}]);
        serde_json::from_value::<rustango::migrate::SchemaSnapshot>(s).expect("snapshot")
    };
    let step = |ty: &str| {
        make_migrations_from(dir.path(), &with(ty), None)
            .expect("makemigrations")
            .expect("a migration")
    };
    step("i32");
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect("initial");
    let d = pool.dialect();
    let (qa, qb) = (d.quote_ident(a), d.quote_ident(b));
    // A live FK the snapshot does not know comes back as it was.
    let mysql = d.kind() == rustango::sql::DialectKind::Mysql;
    if mysql {
        exec(
            pool,
            &format!(
                "ALTER TABLE {qb} ADD CONSTRAINT mr_wc_extra FOREIGN KEY (author_id, region) \
                 REFERENCES {qa} (id, region) ON DELETE CASCADE"
            ),
        )
        .await
        .expect("extra FK");
    }
    let fks = fk_count(pool, b).await;
    let widen = step("i64");
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("widening on {}: {e}", pool.dialect().name()));
    assert_eq!(fk_count(pool, b).await, fks, "FKs kept on {}", d.name());
    exec(
        pool,
        &format!("INSERT INTO {qa} (id, region) VALUES (3000000000, 1)"),
    )
    .await
    .expect("the key is BIGINT");
    exec(
        pool,
        &format!("INSERT INTO {qb} (id, author_id, region) VALUES (1, 3000000000, 1)"),
    )
    .await
    .expect("the FK column is BIGINT");
    assert!(
        exec(
            pool,
            &format!("INSERT INTO {qb} (id, author_id, region) VALUES (2, 3000000000, 2)")
        )
        .await
        .is_err(),
        "the composite FK is back on {}",
        d.name()
    );
    exec(pool, &format!("DELETE FROM {qb}")).await.unwrap();
    exec(pool, &format!("DELETE FROM {qa}")).await.unwrap();
    unapply_with_ledger(pool, dir.path(), &widen.name, ledger)
        .await
        .unwrap_or_else(|e| panic!("narrowing on {}: {e}", d.name()));
    assert_eq!(
        fk_count(pool, b).await,
        fks,
        "FKs kept narrowing on {}",
        d.name()
    );
    exec(
        pool,
        &format!("INSERT INTO {qa} (id, region) VALUES (5, 1)"),
    )
    .await
    .expect("author");
    assert!(
        exec(
            pool,
            &format!("INSERT INTO {qb} (id, author_id, region) VALUES (3, 5, 2)")
        )
        .await
        .is_err(),
        "the composite FK survives the narrowing on {}",
        d.name()
    );
    for t in [b, a, ledger] {
        drop_table(pool, t).await;
    }
}

/// Retyping an FK column, then the key it references, then renaming the
/// column: the FK comes back once, after the key has its new type.
async fn retyped_fk_waits_for_its_key_before_a_rename(pool: &Pool) {
    let (p, c) = ("mr_rr_parent", "mr_rr_child");
    let ledger = "mr_rr_ledger";
    let dir = fresh(pool, &[c, p], ledger).await;
    let with = |ty: &str, fk_col: &str| {
        let key = json!({"name": "id", "column": "id", "ty": ty,
            "nullable": false, "primary_key": true});
        let fk = json!({"name": fk_col, "column": fk_col, "ty": ty, "nullable": false,
            "primary_key": false, "fk": {"kind": "fk", "to": p, "on": "id"}});
        let child_id = json!({"name": "id", "column": "id", "ty": "i64",
            "nullable": false, "primary_key": true});
        snap(vec![table(p, vec![key]), table(c, vec![child_id, fk])])
    };
    let initial = make_migrations_from(dir.path(), &with("i32", "a"), None)
        .expect("makemigrations")
        .expect("a migration");
    let retype = |table: &str, column: &str| {
        Operation::Schema(SchemaChange::AlterColumnType {
            table: table.into(),
            column: column.into(),
            from: "i32".into(),
            to: "i64".into(),
        })
    };
    let mig = Migration {
        name: "0002_retype_rename".into(),
        prev: Some(initial.name.clone()),
        snapshot: with("i64", "b"),
        forward: vec![
            retype(c, "a"),
            retype(p, "id"),
            Operation::Schema(SchemaChange::RenameColumn {
                table: c.into(),
                old_column: "a".into(),
                new_column: "b".into(),
            }),
        ],
        ..initial
    };
    write(dir.path(), &mig);
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("migrate on {}: {e}", pool.dialect().name()));
    assert_eq!(
        fk_count(pool, c).await,
        1,
        "one FK on {}",
        pool.dialect().name()
    );
    let d = pool.dialect();
    let (qp, qc) = (d.quote_ident(p), d.quote_ident(c));
    exec(pool, &format!("INSERT INTO {qp} (id) VALUES (3000000000)"))
        .await
        .expect("the key is BIGINT");
    exec(
        pool,
        &format!("INSERT INTO {qc} (id, b) VALUES (1, 3000000000)"),
    )
    .await
    .expect("the FK column is BIGINT and named b");
    assert!(
        exec(pool, &format!("INSERT INTO {qc} (id, b) VALUES (2, 7)"))
            .await
            .is_err(),
        "the FK is back on {}",
        d.name()
    );
    exec(pool, &format!("DELETE FROM {qc}")).await.unwrap();
    exec(pool, &format!("DELETE FROM {qp}")).await.unwrap();
    unapply_with_ledger(pool, dir.path(), &mig.name, ledger)
        .await
        .unwrap_or_else(|e| panic!("unapply on {}: {e}", d.name()));
    assert_eq!(fk_count(pool, c).await, 1, "one FK after unapply");
    for t in [c, p, ledger] {
        drop_table(pool, t).await;
    }
}

/// Retyping an FK column, then its key, then renaming the table: the FK
/// comes back after the key has its new type (MySQL error 3780 otherwise).
async fn retyped_fk_waits_for_its_key_before_a_table_rename(pool: &Pool) {
    let (p, c, k) = ("mr_rt_parent", "mr_rt_child", "mr_rt_kid");
    let ledger = "mr_rt_ledger";
    let dir = fresh(pool, &[k, c, p], ledger).await;
    let with = |ty: &str, child: &str| {
        let key = json!({"name": "id", "column": "id", "ty": ty,
            "nullable": false, "primary_key": true});
        let fk = json!({"name": "a", "column": "a", "ty": ty, "nullable": false,
            "primary_key": false, "fk": {"kind": "fk", "to": p, "on": "id"}});
        let child_id = json!({"name": "id", "column": "id", "ty": "i64",
            "nullable": false, "primary_key": true});
        snap(vec![table(p, vec![key]), table(child, vec![child_id, fk])])
    };
    let initial = make_migrations_from(dir.path(), &with("i32", c), None)
        .expect("makemigrations")
        .expect("a migration");
    let retype = |table: &str, column: &str| {
        Operation::Schema(SchemaChange::AlterColumnType {
            table: table.into(),
            column: column.into(),
            from: "i32".into(),
            to: "i64".into(),
        })
    };
    let mig = Migration {
        name: "0002_retype_rename_table".into(),
        prev: Some(initial.name.clone()),
        snapshot: with("i64", k),
        forward: vec![
            retype(c, "a"),
            retype(p, "id"),
            Operation::Schema(SchemaChange::RenameTable {
                old_name: c.into(),
                new_name: k.into(),
            }),
        ],
        ..initial
    };
    write(dir.path(), &mig);
    let d = pool.dialect();
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("migrate on {}: {e}", d.name()));
    assert_eq!(fk_count(pool, k).await, 1, "one FK on {}", d.name());
    let (qp, qk) = (d.quote_ident(p), d.quote_ident(k));
    exec(pool, &format!("INSERT INTO {qp} (id) VALUES (3000000000)"))
        .await
        .expect("the key is BIGINT");
    exec(
        pool,
        &format!("INSERT INTO {qk} (id, a) VALUES (1, 3000000000)"),
    )
    .await
    .expect("the FK column is BIGINT");
    assert!(
        exec(pool, &format!("INSERT INTO {qk} (id, a) VALUES (2, 7)"))
            .await
            .is_err(),
        "the FK is back on {}",
        d.name()
    );
    exec(pool, &format!("DELETE FROM {qk}")).await.unwrap();
    exec(pool, &format!("DELETE FROM {qp}")).await.unwrap();
    unapply_with_ledger(pool, dir.path(), &mig.name, ledger)
        .await
        .unwrap_or_else(|e| panic!("unapply on {}: {e}", d.name()));
    assert_eq!(fk_count(pool, c).await, 1, "one FK after unapply");
    for t in [k, c, p, ledger] {
        drop_table(pool, t).await;
    }
}

/// MySQL caps a key at 3072 bytes: a unique `VARCHAR(1000)` or a unique
/// pair of `VARCHAR(500)` is refused by name before any DDL runs.
async fn keys_over_the_mysql_byte_cap_are_refused_up_front(pool: &Pool) {
    let ledger = "mr_wk_ledger";
    let string = |name: &str, len: u32, unique: bool| {
        json!({"name": name, "column": name, "ty": "string", "nullable": false,
            "primary_key": false, "unique": unique, "max_length": len})
    };
    let cases = [
        (
            "mr_wk_one",
            json!({"tables": [table("mr_wk_one", vec![id(), string("code", 1000, true)])]}),
        ),
        (
            "mr_wk_pair",
            json!({
                "tables": [table("mr_wk_pair", vec![id(), string("a", 500, false),
                    string("b", 500, false)])],
                "indexes": [{"name": "mr_wk_pair_a_b_uq", "table": "mr_wk_pair",
                    "columns": ["a", "b"], "unique": true}],
            }),
        ),
    ];
    for (t, snapshot) in cases {
        let dir = fresh(pool, &[t], ledger).await;
        let snapshot: rustango::migrate::SchemaSnapshot =
            serde_json::from_value(snapshot).expect("snapshot");
        make_migrations_from(dir.path(), &snapshot, None)
            .expect("makemigrations")
            .expect("a migration");
        let ran = migrate_with_ledger(pool, dir.path(), ledger).await;
        let d = pool.dialect();
        let created = exec(pool, &format!("SELECT 1 FROM {}", d.quote_ident(t)))
            .await
            .is_ok();
        if d.kind() == rustango::sql::DialectKind::Mysql {
            let err = ran.expect_err("over 3072 bytes").to_string();
            assert!(err.contains("3072") && err.contains(t), "{err}");
            assert!(!created, "nothing ran on MySQL");
        } else {
            ran.unwrap_or_else(|e| panic!("{t} on {}: {e}", d.name()));
            assert!(created, "{t} on {}", d.name());
        }
        drop_table(pool, t).await;
        drop_table(pool, ledger).await;
    }
}

/// A parent keyed on `(a, b)` and `children`, each with the composite FK
/// `parent` on `(a, b)` when `with_fk` holds.
fn composite_snap(p: &str, children: &[(&str, bool)]) -> rustango::migrate::SchemaSnapshot {
    let mut tables = vec![table(p, vec![id(), col("a", false), col("b", false)])];
    for (c, with_fk) in children {
        let mut t = table(c, vec![id(), col("a", false), col("b", false)]);
        if *with_fk {
            t["composite_fks"] = json!([{"name": "parent", "to": p,
                "from": ["a", "b"], "on": ["a", "b"]}]);
        }
        tables.push(t);
    }
    serde_json::from_value(
        json!({"tables": tables, "indexes": [{"name": format!("{p}_ab"),
        "table": p, "columns": ["a", "b"], "unique": true}]}),
    )
    .expect("snapshot")
}

/// Two tables with a composite FK of the same name: MySQL names FKs per
/// database, so each needs its own (1826).
async fn composite_fk_name_on_two_tables(pool: &Pool) {
    let (p, c1, c2) = ("mr_cn_parent", "mr_cn_one", "mr_cn_two");
    let ledger = "mr_cn_ledger";
    let dir = fresh(pool, &[c2, c1, p], ledger).await;
    let step = |one: bool| {
        make_migrations_from(
            dir.path(),
            &composite_snap(p, &[(c1, one), (c2, true)]),
            None,
        )
        .expect("makemigrations")
        .expect("a migration")
    };
    step(true);
    let d = pool.dialect();
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("initial on {}: {e}", d.name()));
    assert_eq!(fk_count(pool, c1).await, 1, "{}", d.name());
    assert_eq!(fk_count(pool, c2).await, 1, "{}", d.name());
    let drop = step(false);
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("drop on {}: {e}", d.name()));
    assert_eq!(fk_count(pool, c1).await, 0, "dropped on {}", d.name());
    assert_eq!(
        fk_count(pool, c2).await,
        1,
        "the other kept on {}",
        d.name()
    );
    unapply_with_ledger(pool, dir.path(), &drop.name, ledger)
        .await
        .unwrap_or_else(|e| panic!("unapply on {}: {e}", d.name()));
    assert_eq!(fk_count(pool, c1).await, 1, "back on {}", d.name());
    for t in [c2, c1, p, ledger] {
        drop_table(pool, t).await;
    }
}

/// A composite FK drop finds the constraint by its columns: one an older
/// migration named `parent`, and one whose table was renamed since.
async fn composite_fk_drop_finds_the_live_name(pool: &Pool) {
    let (p, old, ren, ren2) = ("mr_cl_parent", "mr_cl_old", "mr_cl_ren", "mr_cl_ren2");
    let ledger = "mr_cl_ledger";
    let dir = fresh(pool, &[ren2, ren, old, p], ledger).await;
    let initial = make_migrations_from(
        dir.path(),
        &composite_snap(p, &[(old, true), (ren, true)]),
        None,
    )
    .expect("makemigrations")
    .expect("a migration");
    let d = pool.dialect();
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("initial on {}: {e}", d.name()));
    // What an older migration left: the FK under the bare relation name.
    if d.kind() != rustango::sql::DialectKind::Sqlite {
        let (name, schema) = if d.kind() == rustango::sql::DialectKind::Mysql {
            ("CAST(constraint_name AS CHAR)", "DATABASE()")
        } else {
            ("constraint_name::text", "current_schema()")
        };
        let sql = format!(
            "SELECT {name} FROM information_schema.table_constraints WHERE table_schema = \
             {schema} AND table_name = '{old}' AND constraint_type = 'FOREIGN KEY'"
        );
        let names: Vec<(String,)> = rustango::sql::raw_query_pool(&sql, Vec::new(), pool)
            .await
            .expect("FK names");
        for (n,) in names {
            exec(
                pool,
                &d.drop_foreign_key_sql(rustango::sql::TableTarget::bare(old), &n)
                    .expect("drop"),
            )
            .await
            .expect("drop the FK");
        }
        exec(
            pool,
            &format!(
                "ALTER TABLE {} ADD CONSTRAINT parent FOREIGN KEY (a, b) REFERENCES {} (a, b)",
                d.quote_ident(old),
                d.quote_ident(p)
            ),
        )
        .await
        .expect("the FK under its old name");
    }
    let drop = |table: &str| {
        Operation::Schema(SchemaChange::DropCompositeFk {
            table: table.into(),
            name: "parent".into(),
        })
    };
    let mig = Migration {
        name: "0002_drop_composites".into(),
        prev: Some(initial.name.clone()),
        snapshot: composite_snap(p, &[(old, false), (ren2, false)]),
        forward: vec![
            Operation::Schema(SchemaChange::RenameTable {
                old_name: ren.into(),
                new_name: ren2.into(),
            }),
            drop(old),
            drop(ren2),
        ],
        ..initial
    };
    write(dir.path(), &mig);
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("drop on {}: {e}", d.name()));
    assert_eq!(fk_count(pool, old).await, 0, "old name on {}", d.name());
    assert_eq!(fk_count(pool, ren2).await, 0, "renamed on {}", d.name());
    for t in [ren2, ren, old, p, ledger] {
        drop_table(pool, t).await;
    }
}

/// Unapplying an AddCompositeFk whose table a later op renamed: the FK took
/// the end name, so the drop finds it by the columns the migration left.
async fn composite_fk_unapply_after_a_rename(pool: &Pool) {
    let (p, item, product) = ("mr_cu_parent", "mr_cu_item", "mr_cu_product");
    let ledger = "mr_cu_ledger";
    let dir = fresh(pool, &[product, item, p], ledger).await;
    let initial = make_migrations_from(dir.path(), &composite_snap(p, &[(item, false)]), None)
        .expect("makemigrations")
        .expect("a migration");
    let mig = Migration {
        name: "0002_add_and_rename".into(),
        prev: Some(initial.name.clone()),
        snapshot: composite_snap(p, &[(product, true)]),
        forward: vec![
            Operation::Schema(SchemaChange::AddCompositeFk {
                table: item.into(),
                name: "parent".into(),
                to: p.into(),
                from: vec!["a".into(), "b".into()],
                on: vec!["a".into(), "b".into()],
            }),
            Operation::Schema(SchemaChange::RenameTable {
                old_name: item.into(),
                new_name: product.into(),
            }),
        ],
        ..initial
    };
    write(dir.path(), &mig);
    let d = pool.dialect();
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("migrate on {}: {e}", d.name()));
    assert_eq!(fk_count(pool, product).await, 1, "added on {}", d.name());
    unapply_with_ledger(pool, dir.path(), &mig.name, ledger)
        .await
        .unwrap_or_else(|e| panic!("unapply on {}: {e}", d.name()));
    assert_eq!(fk_count(pool, item).await, 0, "dropped on {}", d.name());
    for t in [product, item, p, ledger] {
        drop_table(pool, t).await;
    }
}

/// A composite FK drop leaves no index behind: MySQL backs an FK on
/// unindexed columns with an index of its name, which DROP FOREIGN KEY keeps.
async fn composite_fk_drop_takes_its_backing_index(pool: &Pool) {
    let (p, c) = ("mr_ci_parent", "mr_ci_child");
    let ledger = "mr_ci_ledger";
    let dir = fresh(pool, &[c, p], ledger).await;
    let step = |with: bool| {
        make_migrations_from(dir.path(), &composite_snap(p, &[(c, with)]), None)
            .expect("makemigrations")
            .expect("a migration")
    };
    step(true);
    let d = pool.dialect();
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("initial on {}: {e}", d.name()));
    let drop = step(false);
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("drop on {}: {e}", d.name()));
    assert_eq!(fk_count(pool, c).await, 0, "{}", d.name());
    assert_eq!(
        index_names(pool, c).await,
        Vec::<String>::new(),
        "{}",
        d.name()
    );
    unapply_with_ledger(pool, dir.path(), &drop.name, ledger)
        .await
        .unwrap_or_else(|e| panic!("unapply on {}: {e}", d.name()));
    assert_eq!(fk_count(pool, c).await, 1, "back on {}", d.name());
    for t in [c, p, ledger] {
        drop_table(pool, t).await;
    }
}

/// A composite FK drop keeps a user's index that only shares the FK's name:
/// the snapshot declares it, so it is not the one MySQL made for the FK.
async fn composite_fk_drop_keeps_a_declared_index_of_its_name(pool: &Pool) {
    let (p, c) = ("mr_cd_parent", "mr_cd_child");
    let ledger = "mr_cd_ledger";
    let dir = fresh(pool, &[c, p], ledger).await;
    let fk_name = format!("{c}_parent_fkey");
    let snap = |with: bool| {
        let mut s = composite_snap(p, &[(c, with)]);
        s.indexes.push(
            serde_json::from_value(
                json!({"name": fk_name, "table": c, "columns": ["a", "b"], "unique": false}),
            )
            .expect("index"),
        );
        s
    };
    make_migrations_from(dir.path(), &snap(true), None)
        .expect("makemigrations")
        .expect("a migration");
    let d = pool.dialect();
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("initial on {}: {e}", d.name()));
    make_migrations_from(dir.path(), &snap(false), None)
        .expect("makemigrations")
        .expect("a migration");
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("drop on {}: {e}", d.name()));
    assert_eq!(fk_count(pool, c).await, 0, "{}", d.name());
    assert_eq!(index_names(pool, c).await, vec![fk_name], "{}", d.name());
    for t in [c, p, ledger] {
        drop_table(pool, t).await;
    }
}

/// A dropped column takes its CHECK and index, whichever way the backend
/// treats them, and the unapply brings both back.
async fn dropped_column_takes_its_check_and_index(pool: &Pool) {
    let t = "mr_dc_item";
    let ledger = "mr_dc_ledger";
    let dir = fresh(pool, &[t], ledger).await;
    let at = |with: bool| {
        let mut fields = vec![id(), col("a", false)];
        let mut extra = json!({"indexes": [], "checks": []});
        if with {
            fields.push(col("b", false));
            extra = json!({
                "indexes": [{"name": "mr_dc_ab", "table": t, "columns": ["a", "b"], "unique": false}],
                "checks": [{"name": "mr_dc_b_pos", "table": t, "expr": "b >= 0"}],
            });
        }
        let mut v = json!({"tables": [table(t, fields)]});
        v["indexes"] = extra["indexes"].clone();
        v["checks"] = extra["checks"].clone();
        let snap: rustango::migrate::SchemaSnapshot = serde_json::from_value(v).expect("snapshot");
        make_migrations_from(dir.path(), &snap, None)
            .expect("makemigrations")
            .expect("a migration")
    };
    at(true);
    let d = pool.dialect();
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("initial on {}: {e}", d.name()));
    let drop = at(false);
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("drop on {}: {e}", d.name()));
    assert_eq!(
        index_names(pool, t).await,
        Vec::<String>::new(),
        "{}",
        d.name()
    );
    exec(
        pool,
        &format!("INSERT INTO {} (a) VALUES (-1)", d.quote_ident(t)),
    )
    .await
    .unwrap_or_else(|e| panic!("no CHECK left on {}: {e}", d.name()));
    exec(pool, &format!("DELETE FROM {}", d.quote_ident(t)))
        .await
        .expect("clear");
    runner_on(ledger)
        .accept_data_loss(true)
        .unapply(pool, dir.path(), &drop.name)
        .await
        .unwrap_or_else(|e| panic!("unapply on {}: {e}", d.name()));
    assert_eq!(index_names(pool, t).await, ["mr_dc_ab"], "{}", d.name());
    let refused = exec(
        pool,
        &format!("INSERT INTO {} (a, b) VALUES (1, -1)", d.quote_ident(t)),
    )
    .await;
    assert!(refused.is_err(), "the CHECK is back on {}", d.name());
    for t in [t, ledger] {
        drop_table(pool, t).await;
    }
}

/// `t`'s index names, primary key aside, from the catalog.
async fn index_names(pool: &Pool, t: &str) -> Vec<String> {
    let sql = match pool.dialect().kind() {
        rustango::sql::DialectKind::Sqlite => format!(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = '{t}' \
             AND name NOT LIKE 'sqlite_autoindex%' ORDER BY name"
        ),
        rustango::sql::DialectKind::Mysql => format!(
            "SELECT DISTINCT CAST(index_name AS CHAR) FROM information_schema.statistics \
             WHERE table_schema = DATABASE() AND table_name = '{t}' \
             AND index_name <> 'PRIMARY' ORDER BY 1"
        ),
        _ => format!(
            "SELECT indexname::text FROM pg_indexes WHERE schemaname = current_schema() \
             AND tablename = '{t}' AND indexname <> '{t}_pkey' ORDER BY 1"
        ),
    };
    rustango::sql::raw_query_pool::<(String,)>(&sql, Vec::new(), pool)
        .await
        .expect("index names")
        .into_iter()
        .map(|(n,)| n)
        .collect()
}

/// FKs on `t`, from the catalog.
async fn fk_count(pool: &Pool, t: &str) -> i64 {
    let sql = match pool.dialect().kind() {
        // One row per key column; `id` is the FK.
        rustango::sql::DialectKind::Sqlite => {
            format!("SELECT COUNT(DISTINCT id) FROM pragma_foreign_key_list('{t}')")
        }
        name => format!(
            "SELECT COUNT(*) FROM information_schema.table_constraints \
             WHERE table_schema = {} AND table_name = '{t}' \
             AND constraint_type = 'FOREIGN KEY'",
            if name == rustango::sql::DialectKind::Mysql {
                "DATABASE()"
            } else {
                "current_schema()"
            }
        ),
    };
    let n: Vec<(i64,)> = rustango::sql::raw_query_pool(&sql, Vec::new(), pool)
        .await
        .expect("count FKs");
    n[0].0
}

/// A widened key beside a table created, a column added and one dropped in
/// the same migration: each referencing FK ends up there once, or gone.
async fn referenced_key_widens_beside_new_fks(pool: &Pool) {
    let (a, kid, pal, old) = ("mr_wn_author", "mr_wn_kid", "mr_wn_pal", "mr_wn_old");
    let ledger = "mr_wn_ledger";
    let dir = fresh(pool, &[kid, pal, old, a], ledger).await;
    let key = |ty: &str| json!({"name": "id", "column": "id", "ty": ty, "nullable": false, "primary_key": true});
    let fk_col = |ty: &str| {
        json!({"name": "author_id", "column": "author_id", "ty": ty, "nullable": true,
            "primary_key": false,
            "fk": {"kind": "fk", "to": a, "on": "id", "on_delete": "CASCADE"}})
    };
    let initial = make_migrations_from(
        dir.path(),
        &snap(vec![
            table(a, vec![key("i32")]),
            table(pal, vec![key("i64")]),
            table(old, vec![key("i64"), fk_col("i32")]),
        ]),
        None,
    )
    .expect("makemigrations")
    .expect("a migration");
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect("initial");
    let s = |t: &str| t.to_owned();
    let mig = Migration {
        name: "0002_widen".into(),
        prev: Some(initial.name.clone()),
        snapshot: snap(vec![
            table(a, vec![key("i64")]),
            table(pal, vec![key("i64"), fk_col("i64")]),
            table(old, vec![key("i64")]),
            table(kid, vec![key("i64"), fk_col("i64")]),
        ]),
        forward: vec![
            Operation::Schema(SchemaChange::AlterColumnType {
                table: s(a),
                column: s("id"),
                from: s("i32"),
                to: s("i64"),
            }),
            Operation::Schema(SchemaChange::CreateTable(s(kid))),
            Operation::Schema(SchemaChange::AddColumn {
                table: s(pal),
                column: s("author_id"),
            }),
            Operation::Schema(SchemaChange::DropColumn {
                table: s(old),
                column: s("author_id"),
            }),
        ],
        ..initial
    };
    write(dir.path(), &mig);
    let name = pool.dialect().kind();
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("widening on {name}: {e}"));
    assert_eq!(
        (
            fk_count(pool, kid).await,
            fk_count(pool, pal).await,
            fk_count(pool, old).await
        ),
        (1, 1, 0),
        "FKs on {name}"
    );
    runner_on(ledger)
        .accept_data_loss(true)
        .unapply(pool, dir.path(), &mig.name)
        .await
        .unwrap_or_else(|e| panic!("narrowing on {name}: {e}"));
    assert_eq!(
        (fk_count(pool, pal).await, fk_count(pool, old).await),
        (0, 1),
        "FKs after unapply on {name}"
    );
    for t in [kid, pal, old, a, ledger] {
        drop_table(pool, t).await;
    }
}

/// Widening a key an M2M junction references: MySQL widens the junction
/// column with it, so the junction's FK comes back (MySQL error 3780 otherwise).
async fn referenced_key_widens_its_junction(pool: &Pool) {
    let (post, tag, through) = ("mr_wj_post", "mr_wj_tag", "mr_wj_post_tags");
    let ledger = "mr_wj_ledger";
    let dir = fresh(pool, &[through, post, tag], ledger).await;
    let with = |ty: &str| -> rustango::migrate::SchemaSnapshot {
        let key = json!({"name": "id", "column": "id", "ty": ty, "nullable": false,
            "primary_key": true});
        serde_json::from_value(json!({
            "tables": [table(post, vec![id()]), table(tag, vec![key])],
            "m2m_tables": [{"through": through, "src_table": post, "src_col": "post_id",
                "dst_table": tag, "dst_col": "tag_id"}],
        }))
        .expect("snapshot")
    };
    let step = |ty: &str| {
        make_migrations_from(dir.path(), &with(ty), None)
            .expect("makemigrations")
            .expect("a migration")
    };
    step("i32");
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect("initial");
    let widen = step("i64");
    let name = pool.dialect().kind();
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("widening on {name}: {e}"));
    assert_eq!(fk_count(pool, through).await, 2, "junction FKs on {name}");
    let d = pool.dialect();
    let (qp, qt, qj) = (
        d.quote_ident(post),
        d.quote_ident(tag),
        d.quote_ident(through),
    );
    exec(pool, &format!("INSERT INTO {qp} (id) VALUES (1)"))
        .await
        .unwrap();
    exec(pool, &format!("INSERT INTO {qt} (id) VALUES (3000000000)"))
        .await
        .expect("the PK is BIGINT");
    exec(
        pool,
        &format!("INSERT INTO {qj} (post_id, tag_id) VALUES (1, 3000000000)"),
    )
    .await
    .expect("the junction column is BIGINT");
    assert!(
        exec(
            pool,
            &format!("INSERT INTO {qj} (post_id, tag_id) VALUES (1, 7)")
        )
        .await
        .is_err(),
        "the junction FK is back on {name}"
    );
    for t in [through, post, tag] {
        exec(pool, &format!("DELETE FROM {}", d.quote_ident(t)))
            .await
            .unwrap();
    }
    unapply_with_ledger(pool, dir.path(), &widen.name, ledger)
        .await
        .unwrap_or_else(|e| panic!("narrowing on {name}: {e}"));
    assert_eq!(
        fk_count(pool, through).await,
        2,
        "junction FKs after unapply on {name}"
    );
    for t in [through, post, tag, ledger] {
        drop_table(pool, t).await;
    }
}

/// Rolling back drops that follow a column rename: the CHECK and the
/// partial index come back once the rename is undone, not before it.
async fn rollback_after_rename_restores_check_and_partial_index(pool: &Pool) {
    let t = "mr_rn_item";
    let ledger = "mr_rn_ledger";
    let dir = fresh(pool, &[t], ledger).await;
    let name = pool.dialect().kind();
    // MySQL refuses to rename a column a CHECK reads (3959): the drop goes first.
    let check = true;
    let mut before = json!({
        "tables": [table(t, vec![id(), col("n", true)])],
        "indexes": [{"name": "mr_rn_pos_idx", "table": t, "columns": ["n"],
            "unique": false, "where_clause": "n > 0"}],
    });
    if check {
        before["checks"] = json!([{"name": "mr_rn_ck", "table": t, "expr": "n >= 0"}]);
    }
    let exclude = name == rustango::sql::DialectKind::Postgres;
    if exclude {
        before["excludes"] = json!([{"name": "mr_rn_ex", "table": t, "using": "btree",
            "elements": [["n", "="]], "where_clause": "n > 100"}]);
    }
    let initial = make_migrations_from(
        dir.path(),
        &serde_json::from_value(before).expect("snapshot"),
        None,
    )
    .expect("makemigrations")
    .expect("a migration");
    let mut forward = vec![Operation::Schema(SchemaChange::RenameColumn {
        table: t.into(),
        old_column: "n".into(),
        new_column: "m".into(),
    })];
    if check {
        forward.push(Operation::Schema(SchemaChange::DropCheckConstraint {
            name: "mr_rn_ck".into(),
            table: t.into(),
        }));
    }
    forward.push(Operation::Schema(SchemaChange::DropIndex {
        name: "mr_rn_pos_idx".into(),
        table: t.into(),
    }));
    if exclude {
        forward.push(Operation::Schema(SchemaChange::DropExclusionConstraint {
            name: "mr_rn_ex".into(),
            table: t.into(),
        }));
    }
    let mig = Migration {
        name: "0002_rename".into(),
        prev: Some(initial.name.clone()),
        snapshot: snap(vec![table(t, vec![id(), col("m", true)])]),
        forward,
        ..initial
    };
    write(dir.path(), &mig);
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("rename on {name}: {e}"));
    unapply_with_ledger(pool, dir.path(), &mig.name, ledger)
        .await
        .unwrap_or_else(|e| panic!("rollback on {name}: {e}"));
    let q = pool.dialect().quote_ident(t);
    exec(pool, &format!("INSERT INTO {q} (n) VALUES (1)"))
        .await
        .unwrap_or_else(|e| panic!("`n` is back on {name}: {e}"));
    if check {
        assert!(
            exec(pool, &format!("INSERT INTO {q} (n) VALUES (-1)"))
                .await
                .is_err(),
            "the CHECK is back on {name}"
        );
    }
    if exclude {
        exec(pool, &format!("INSERT INTO {q} (n) VALUES (101)"))
            .await
            .unwrap();
        assert!(
            exec(pool, &format!("INSERT INTO {q} (n) VALUES (101)"))
                .await
                .is_err(),
            "the exclusion constraint is back"
        );
    }
    for d in [t, ledger] {
        drop_table(pool, d).await;
    }
}

/// A CHECK and a partial index dropped with their renamed table, before or
/// after the rename: rolling back creates each once.
async fn rollback_of_a_renamed_dropped_table_restores_its_check_once(pool: &Pool) {
    let (t, u) = ("mr_rt_item", "mr_rt_moved");
    let ledger = "mr_rt_ledger";
    let name = pool.dialect().kind();
    if name == rustango::sql::DialectKind::Sqlite {
        return; // Its CHECK drop rebuilds the table, refused before a later DropTable.
    }
    let rename = || {
        Operation::Schema(SchemaChange::RenameTable {
            old_name: t.into(),
            new_name: u.into(),
        })
    };
    let drops = |on: &str| {
        vec![
            Operation::Schema(SchemaChange::DropCheckConstraint {
                name: "mr_rt_ck".into(),
                table: on.into(),
            }),
            Operation::Schema(SchemaChange::DropIndex {
                name: "mr_rt_pos_idx".into(),
                table: on.into(),
            }),
        ]
    };
    let before_rename = [drops(t), vec![rename()]].concat();
    let after_rename = [vec![rename()], drops(u)].concat();
    for mut forward in [before_rename, after_rename] {
        forward.push(Operation::Schema(SchemaChange::DropTable(u.into())));
        let dir = fresh(pool, &[t, u], ledger).await;
        let before = json!({
            "tables": [table(t, vec![id(), col("n", true)])],
            "indexes": [{"name": "mr_rt_pos_idx", "table": t, "columns": ["n"],
                "unique": false, "where_clause": "n > 0"}],
            "checks": [{"name": "mr_rt_ck", "table": t, "expr": "n >= 0"}],
        });
        let initial = make_migrations_from(
            dir.path(),
            &serde_json::from_value(before).expect("snapshot"),
            None,
        )
        .expect("makemigrations")
        .expect("a migration");
        let mig = Migration {
            name: "0002_drop".into(),
            prev: Some(initial.name.clone()),
            snapshot: snap(vec![]),
            forward,
            ..initial
        };
        write(dir.path(), &mig);
        migrate_with_ledger(pool, dir.path(), ledger)
            .await
            .unwrap_or_else(|e| panic!("drop on {name}: {e}"));
        runner_on(ledger)
            .accept_data_loss(true)
            .unapply(pool, dir.path(), &mig.name)
            .await
            .unwrap_or_else(|e| panic!("rollback on {name}: {e}"));
        let q = pool.dialect().quote_ident(t);
        exec(pool, &format!("INSERT INTO {q} (n) VALUES (1)"))
            .await
            .unwrap_or_else(|e| panic!("`{t}` is back on {name}: {e}"));
        assert!(
            exec(pool, &format!("INSERT INTO {q} (n) VALUES (-1)"))
                .await
                .is_err(),
            "the CHECK is back on {name}"
        );
    }
    for d in [t, u, ledger] {
        drop_table(pool, d).await;
    }
}

/// Two branches add a column each. Going back to one branch unapplies the
/// other; SQLite rebuilt the table from the shared parent's snapshot and
/// refused to lose the first branch's column.
async fn unapplying_one_branch_keeps_the_others_column(pool: &Pool) {
    let t = "mr_br_item";
    let ledger = "mr_br_ledger";
    let dir = fresh(pool, &[t], ledger).await;
    let initial = make_migrations_from(dir.path(), &snap(vec![table(t, vec![id()])]), None)
        .expect("makemigrations")
        .expect("a migration");
    let branch = |name: &str, column: &str| Migration {
        name: name.into(),
        prev: Some(initial.name.clone()),
        snapshot: snap(vec![table(t, vec![id(), col(column, true)])]),
        forward: vec![Operation::Schema(SchemaChange::AddColumn {
            table: t.into(),
            column: column.into(),
        })],
        ..initial.clone()
    };
    write(dir.path(), &branch("0002_a", "a"));
    write(dir.path(), &branch("0002_b", "b"));
    write(
        dir.path(),
        &Migration {
            name: "0003_merge".into(),
            prev: Some("0002_b".into()),
            merges: vec!["0002_a".into()],
            snapshot: snap(vec![table(t, vec![id(), col("a", true), col("b", true)])]),
            forward: Vec::new(),
            ..initial.clone()
        },
    );
    let name = pool.dialect().kind();
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("both branches on {name}: {e}"));
    rustango::migrate::migrate_to_with_ledger(pool, dir.path(), "0002_a", ledger)
        .await
        .unwrap_or_else(|e| panic!("back to one branch on {name}: {e}"));
    let q = pool.dialect().quote_ident(t);
    exec(pool, &format!("INSERT INTO {q} (a) VALUES (1)"))
        .await
        .unwrap_or_else(|e| panic!("`a` kept on {name}: {e}"));
    assert!(
        exec(pool, &format!("INSERT INTO {q} (b) VALUES (1)"))
            .await
            .is_err(),
        "`b` gone on {name}"
    );
    for d in [t, ledger] {
        drop_table(pool, d).await;
    }
}

/// One branch adds a column, the other drops one. SQLite rebuilt the table
/// for the drop from its own branch's snapshot, which lacks the first column.
async fn applying_a_branch_keeps_the_others_column(pool: &Pool) {
    let t = "mr_bra_item";
    let ledger = "mr_bra_ledger";
    let dir = fresh(pool, &[t], ledger).await;
    let initial = make_migrations_from(
        dir.path(),
        &snap(vec![table(t, vec![id(), col("x", true)])]),
        None,
    )
    .expect("makemigrations")
    .expect("a migration");
    let step = |name: &str, fields: Vec<Value>, change: SchemaChange| Migration {
        name: name.into(),
        prev: Some(initial.name.clone()),
        snapshot: snap(vec![table(t, fields)]),
        forward: vec![Operation::Schema(change)],
        ..initial.clone()
    };
    write(
        dir.path(),
        &step(
            "0002_a",
            vec![id(), col("x", true), col("a", true)],
            SchemaChange::AddColumn {
                table: t.into(),
                column: "a".into(),
            },
        ),
    );
    write(
        dir.path(),
        &step(
            "0002_b",
            vec![id()],
            SchemaChange::DropColumn {
                table: t.into(),
                column: "x".into(),
            },
        ),
    );
    write(
        dir.path(),
        &Migration {
            name: "0003_merge".into(),
            prev: Some("0002_b".into()),
            merges: vec!["0002_a".into()],
            snapshot: snap(vec![table(t, vec![id(), col("a", true)])]),
            forward: Vec::new(),
            ..initial.clone()
        },
    );
    let name = pool.dialect().kind();
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("both branches on {name}: {e}"));
    let q = pool.dialect().quote_ident(t);
    exec(pool, &format!("INSERT INTO {q} (a) VALUES (1)"))
        .await
        .unwrap_or_else(|e| panic!("`a` kept on {name}: {e}"));
    for d in [t, ledger] {
        drop_table(pool, d).await;
    }
}

fn slow(_pool: Pool) -> MigrationCallbackFut {
    Box::pin(async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        Ok(())
    })
}
rustango::register_migration_callback!("mr_slow", slow);

fn id() -> Value {
    json!({"name": "id", "column": "id", "ty": "i64", "nullable": false,
           "primary_key": true, "auto": true})
}

fn col(name: &str, nullable: bool) -> Value {
    json!({"name": name, "column": name, "ty": "i64", "nullable": nullable,
           "primary_key": false})
}

/// A column added behind another session's open transaction on the table
/// gives up after the table lock timeout, naming the table, and applies once
/// the lock is free. SQLite waits its busy timeout instead.
async fn a_blocked_alter_gives_up_after_the_lock_timeout(pool: &Pool) {
    use rustango::migrate::{with_table_lock_timeout, MigrateError, TableLockTimeout};
    if pool.dialect().kind() == rustango::sql::DialectKind::Sqlite {
        return;
    }
    let t = "mr_lt_item";
    let ledger = "mr_lt_ledger";
    let dir = fresh(pool, &[t], ledger).await;
    let step = |fields: Vec<Value>| {
        make_migrations_from(dir.path(), &snap(vec![table(t, fields)]), None)
            .expect("makemigrations")
            .expect("a migration")
    };
    step(vec![id()]);
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect("initial");
    step(vec![id(), col("n", true)]);
    let mut holder = pool.acquire().await.expect("holder");
    let mut htx = holder.begin().await.expect("begin");
    let qt = pool.dialect().quote_ident(t);
    let _: Vec<(i64,)> =
        rustango::sql::raw_query_tx(&format!("SELECT COUNT(*) FROM {qt}"), Vec::new(), &mut htx)
            .await
            .expect("read under the holder");
    let blocked = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        with_table_lock_timeout(
            TableLockTimeout::from_secs(1).unwrap(),
            migrate_with_ledger(pool, dir.path(), ledger),
        ),
    )
    .await;
    htx.rollback().await.expect("release");
    drop(holder);
    let e = blocked
        .expect("the lock timeout ends the wait")
        .expect_err("blocked");
    match &e {
        MigrateError::TableLocked { table, .. } => assert_eq!(table.as_deref(), Some(t)),
        other => panic!(
            "expected TableLocked on {}, got {other:?}",
            pool.dialect().name()
        ),
    }
    assert!(e.to_string().contains("table_lock_timeout_secs"), "{e}");
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect("applies once the lock is free");
    for t in [t, ledger] {
        drop_table(pool, t).await;
    }
}

/// A non-atomic `CREATE INDEX CONCURRENTLY` waits out an older open
/// transaction instead of timing out into an INVALID index (PG only).
async fn a_concurrent_index_waits_out_an_old_transaction(pool: &Pool) {
    use rustango::migrate::{with_table_lock_timeout, TableLockTimeout};
    if pool.dialect().kind() != rustango::sql::DialectKind::Postgres {
        return;
    }
    let t = "mr_cic_item";
    let ledger = "mr_cic_ledger";
    let dir = fresh(pool, &[t], ledger).await;
    write(dir.path(), &creates("0001_cic", None, &[t], &[t], &[]));
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect("initial");
    let mut cic = creates("0002_cic", Some("0001_cic"), &[], &[t], &[]);
    cic.atomic = false;
    cic.forward.push(Operation::Data(DataOp {
        sql: format!("CREATE INDEX CONCURRENTLY IF NOT EXISTS mr_cic_n ON {t} (n)"),
        reverse_sql: None,
        reversible: false,
    }));
    write(dir.path(), &cic);
    // An open transaction that wrote the table: CONCURRENTLY waits for it.
    let holder_pool = pool.clone();
    let (held_tx, held) = tokio::sync::oneshot::channel();
    let holder = tokio::spawn(async move {
        let mut conn = holder_pool.acquire().await.expect("holder");
        let mut tx = conn.begin().await.expect("begin");
        rustango::sql::raw_execute_tx(
            "INSERT INTO mr_cic_item (id, n) VALUES (1, 1)",
            Vec::new(),
            &mut tx,
        )
        .await
        .expect("write");
        held_tx.send(()).unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        tx.rollback().await.expect("release");
    });
    held.await.unwrap();
    let r = with_table_lock_timeout(
        TableLockTimeout::from_secs(1).unwrap(),
        migrate_with_ledger(pool, dir.path(), ledger),
    )
    .await;
    holder.await.unwrap();
    r.expect("waits for the old transaction, then builds the index");
    let valid: Vec<(bool,)> = rustango::sql::raw_query_pool(
        "SELECT i.indisvalid FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
         WHERE c.relname = 'mr_cic_n'",
        Vec::new(),
        pool,
    )
    .await
    .expect("catalog");
    assert_eq!(valid, [(true,)]);
    for t in [t, ledger] {
        drop_table(pool, t).await;
    }
}

/// A data op that times out after a schema op names no table: the schema
/// op's table is not the one it waited for (PG: one transaction).
async fn a_timed_out_data_op_names_no_table(pool: &Pool) {
    use rustango::migrate::{with_table_lock_timeout, MigrateError, TableLockTimeout};
    if pool.dialect().kind() != rustango::sql::DialectKind::Postgres {
        return;
    }
    let (t, other) = ("mr_tn_item", "mr_tn_other");
    let ledger = "mr_tn_ledger";
    let dir = fresh(pool, &[t, other], ledger).await;
    write(
        dir.path(),
        &creates("0001_tn", None, &[t, other], &[t, other], &[]),
    );
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect("initial");
    exec(pool, &format!("INSERT INTO {other} (id, n) VALUES (1, 0)"))
        .await
        .expect("row");
    let mut next = creates("0002_tn", Some("0001_tn"), &[], &[], &[]);
    next.snapshot = snap(vec![
        table(t, vec![id(), col("n", true), col("m", true)]),
        table(other, vec![id(), col("n", true)]),
    ]);
    next.forward = vec![
        Operation::Schema(SchemaChange::AddColumn {
            table: t.into(),
            column: "m".into(),
        }),
        Operation::Data(DataOp {
            sql: format!("UPDATE {other} SET n = 1 WHERE id = 1"),
            reverse_sql: None,
            reversible: false,
        }),
    ];
    write(dir.path(), &next);
    let mut holder = pool.acquire().await.expect("holder");
    let mut htx = holder.begin().await.expect("begin");
    rustango::sql::raw_execute_tx(
        &format!("UPDATE {other} SET n = 2 WHERE id = 1"),
        Vec::new(),
        &mut htx,
    )
    .await
    .expect("row lock");
    let r = with_table_lock_timeout(
        TableLockTimeout::from_secs(1).unwrap(),
        migrate_with_ledger(pool, dir.path(), ledger),
    )
    .await;
    htx.rollback().await.expect("release");
    drop(holder);
    match r {
        Err(MigrateError::TableLocked { table, .. }) => assert_eq!(table, None),
        other => panic!("expected TableLocked, got {other:?}"),
    }
    for t in [t, other, ledger] {
        drop_table(pool, t).await;
    }
}

/// Retyping, resizing, filling NULLs and commenting columns in one migration
/// keeps every row (MySQL restates each column once, not per change).
async fn multi_attribute_alter_keeps_rows(pool: &Pool) {
    let t = "mr_ma_item";
    let ledger = "mr_ma_ledger";
    let dir = fresh(pool, &[t], ledger).await;
    let with = |after: bool| {
        let id = json!({"name": "id", "column": "id", "ty": "i64", "nullable": false, "primary_key": true});
        let (x, y) = if after {
            (
                json!({"name": "x", "column": "x", "ty": "i64", "nullable": false,
                       "primary_key": false, "default": "0"}),
                json!({"name": "y", "column": "y", "ty": "i64", "nullable": false,
                       "primary_key": false, "default": "5", "db_comment": "n"}),
            )
        } else {
            (
                json!({"name": "x", "column": "x", "ty": "string", "nullable": true,
                       "primary_key": false, "max_length": 20}),
                json!({"name": "y", "column": "y", "ty": "i32", "nullable": false,
                       "primary_key": false}),
            )
        };
        snap(vec![table(t, vec![id, x, y])])
    };
    let step = |after: bool| {
        make_migrations_from(dir.path(), &with(after), None)
            .expect("makemigrations")
            .expect("a migration")
    };
    step(false);
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect("initial");
    let d = pool.dialect();
    let qt = d.quote_ident(t);
    exec(
        pool,
        &format!("INSERT INTO {qt} (id, x, y) VALUES (1, '7', 2), (2, NULL, 4)"),
    )
    .await
    .expect("rows");
    let alter = step(true);
    assert_eq!(alter.forward.len(), 5, "{:?}", alter.forward);
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("alter on {}: {e}", d.name()));
    let rows: Vec<(i64, i64, i64)> = rustango::sql::raw_query_pool(
        &format!("SELECT id, x, y FROM {qt} ORDER BY id"),
        Vec::new(),
        pool,
    )
    .await
    .expect("read back");
    assert_eq!(rows, [(1, 7, 2), (2, 0, 4)], "on {}", d.name());
    exec(
        pool,
        &format!("INSERT INTO {qt} (id, x, y) VALUES (3, 3000000000, 3000000000)"),
    )
    .await
    .expect("both columns are BIGINT");
    assert!(
        exec(
            pool,
            &format!("INSERT INTO {qt} (id, x, y) VALUES (4, NULL, 1)")
        )
        .await
        .is_err(),
        "x is NOT NULL on {}",
        d.name()
    );
    for t in [t, ledger] {
        drop_table(pool, t).await;
    }
}

/// A unique string key and the FK column on it both retyped to BIGINT:
/// the FK comes back once and the rows survive.
async fn string_key_and_its_fk_retype_to_bigint(pool: &Pool) {
    let (p, c) = ("mr_rf_parent", "mr_rf_child");
    let ledger = "mr_rf_ledger";
    let dir = fresh(pool, &[c, p], ledger).await;
    let with = |after: bool| {
        let (ty, max) = if after {
            ("i64", None)
        } else {
            ("string", Some(20))
        };
        let id = json!({"name": "id", "column": "id", "ty": "i64", "nullable": false, "primary_key": true});
        let key = json!({"name": "k", "column": "k", "ty": ty, "nullable": false,
            "primary_key": false, "unique": true, "max_length": max});
        let fk = json!({"name": "p", "column": "p", "ty": ty, "nullable": false,
            "primary_key": false, "max_length": max,
            "fk": {"kind": "fk", "to": p, "on": "k"}});
        snap(vec![
            table(p, vec![id.clone(), key]),
            table(c, vec![id, fk]),
        ])
    };
    let step = |after: bool| {
        make_migrations_from(dir.path(), &with(after), None)
            .expect("makemigrations")
            .expect("a migration")
    };
    step(false);
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect("initial");
    let d = pool.dialect();
    let (qp, qc) = (d.quote_ident(p), d.quote_ident(c));
    exec(pool, &format!("INSERT INTO {qp} (id, k) VALUES (1, '7')"))
        .await
        .unwrap();
    exec(pool, &format!("INSERT INTO {qc} (id, p) VALUES (1, '7')"))
        .await
        .unwrap();
    let retype = step(true);
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("retype on {}: {e}", d.name()));
    assert_eq!(fk_count(pool, c).await, 1, "one FK on {}", d.name());
    let rows: Vec<(i64, i64)> =
        rustango::sql::raw_query_pool(&format!("SELECT id, p FROM {qc}"), Vec::new(), pool)
            .await
            .expect("read back");
    assert_eq!(rows, [(1, 7)], "on {}", d.name());
    exec(
        pool,
        &format!("INSERT INTO {qp} (id, k) VALUES (2, 3000000000)"),
    )
    .await
    .expect("the key is BIGINT");
    exec(
        pool,
        &format!("INSERT INTO {qc} (id, p) VALUES (2, 3000000000)"),
    )
    .await
    .expect("the FK column is BIGINT");
    assert!(
        exec(pool, &format!("INSERT INTO {qc} (id, p) VALUES (3, 8)"))
            .await
            .is_err(),
        "the FK is back on {}",
        d.name()
    );
    assert!(
        exec(pool, &format!("INSERT INTO {qp} (id, k) VALUES (3, 7)"))
            .await
            .is_err(),
        "the key is still unique on {}",
        d.name()
    );
    exec(pool, &format!("DELETE FROM {qc} WHERE id = 2"))
        .await
        .unwrap();
    exec(pool, &format!("DELETE FROM {qp} WHERE id = 2"))
        .await
        .unwrap();
    unapply_with_ledger(pool, dir.path(), &retype.name, ledger)
        .await
        .unwrap_or_else(|e| panic!("unapply on {}: {e}", d.name()));
    assert_eq!(
        fk_count(pool, c).await,
        1,
        "one FK after unapply on {}",
        d.name()
    );
    for t in [c, p, ledger] {
        drop_table(pool, t).await;
    }
}

/// The FK definitions PG holds on `table`, by name.
/// `server_version_num`, e.g. 160004.
async fn pg_version(pool: &Pool) -> i32 {
    let v: Vec<(i32,)> = rustango::sql::raw_query_pool(
        "SELECT current_setting('server_version_num')::int",
        Vec::new(),
        pool,
    )
    .await
    .expect("server version");
    v[0].0
}

async fn pg_fk_defs(pool: &Pool, table: &str) -> Vec<(String, String)> {
    rustango::sql::raw_query_pool(
        &format!(
            "SELECT conname::text, pg_get_constraintdef(oid) FROM pg_constraint \
             WHERE contype = 'f' AND conrelid = '{table}'::regclass ORDER BY conname"
        ),
        Vec::new(),
        pool,
    )
    .await
    .expect("FK defs")
}

/// PG keeps FKs a retype cannot rebuild from the snapshot: one from a table no
/// model owns, and options the snapshot does not hold (DEFERRABLE, ON UPDATE).
async fn pg_retype_keeps_fks_as_they_were(pool: &Pool) {
    if pool.dialect().kind() != rustango::sql::DialectKind::Postgres {
        return;
    }
    let (p, c, raw) = ("mr_pf_parent", "mr_pf_child", "mr_pf_raw");
    let ledger = "mr_pf_ledger";
    let dir = fresh(pool, &[raw, c, p], ledger).await;
    let with = |id: &str, k: &str| {
        let max = (k == "string").then_some(20);
        let pid =
            json!({"name": "id", "column": "id", "ty": id, "nullable": false, "primary_key": true});
        let key = json!({"name": "k", "column": "k", "ty": k, "nullable": false,
            "primary_key": false, "unique": true, "max_length": max});
        let cid = json!({"name": "id", "column": "id", "ty": "i64", "nullable": false, "primary_key": true});
        let fk = json!({"name": "p", "column": "p", "ty": k, "nullable": false,
            "primary_key": false, "max_length": max,
            "fk": {"kind": "fk", "to": p, "on": "k"}});
        snap(vec![table(p, vec![pid, key]), table(c, vec![cid, fk])])
    };
    let step = |id: &str, k: &str| {
        make_migrations_from(dir.path(), &with(id, k), None)
            .expect("makemigrations")
            .expect("a migration")
    };
    step("i32", "string");
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect("initial");
    exec(pool, &format!("CREATE TABLE {raw} (id BIGINT PRIMARY KEY, pid INTEGER REFERENCES {p} (id) ON UPDATE CASCADE DEFERRABLE INITIALLY DEFERRED)"))
        .await
        .unwrap();
    exec(
        pool,
        &format!("ALTER TABLE {c} ALTER CONSTRAINT {c}_p_fkey DEFERRABLE INITIALLY DEFERRED"),
    )
    .await
    .unwrap();
    let (raw_fks, child_fks) = (pg_fk_defs(pool, raw).await, pg_fk_defs(pool, c).await);
    // INTEGER to BIGINT still compares: PG keeps the FK on its own.
    step("i64", "string");
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect("widen");
    assert_eq!(
        pg_fk_defs(pool, raw).await,
        raw_fks,
        "the unmanaged FK is kept"
    );
    // A string key to BIGINT: the managed FK comes back as it was, DEFERRABLE.
    step("i64", "i64");
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect("retype");
    assert_eq!(
        pg_fk_defs(pool, c).await,
        child_fks,
        "the managed FK as it was"
    );
    assert_eq!(pg_fk_defs(pool, raw).await, raw_fks);
    for t in [raw, c, p, ledger] {
        drop_table(pool, t).await;
    }
}

/// An FK from another schema to a retyped PG key is dropped and added back
/// there, not in the migrating schema; it cannot follow, so the retype fails whole.
async fn pg_retype_moves_fks_in_their_schema(pool: &Pool) {
    if pool.dialect().kind() != rustango::sql::DialectKind::Postgres {
        return;
    }
    let (p, other) = ("mr_ps_parent", "mr_ps_other");
    let ledger = "mr_ps_ledger";
    exec(pool, &format!("DROP SCHEMA IF EXISTS {other} CASCADE"))
        .await
        .unwrap();
    let dir = fresh(pool, &[p], ledger).await;
    let with = |k: &str| {
        let id = json!({"name": "id", "column": "id", "ty": "i64", "nullable": false, "primary_key": true});
        let key = json!({"name": "k", "column": "k", "ty": k, "nullable": false,
            "primary_key": false, "unique": true, "max_length": (k == "string").then_some(20)});
        snap(vec![table(p, vec![id, key])])
    };
    let step = |k: &str| {
        make_migrations_from(dir.path(), &with(k), None)
            .expect("makemigrations")
            .expect("a migration")
    };
    step("string");
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect("initial");
    exec(pool, &format!("CREATE SCHEMA {other}")).await.unwrap();
    exec(pool, &format!("CREATE TABLE {other}.x (id BIGINT PRIMARY KEY, k VARCHAR(20) CONSTRAINT mr_ps_x_fk REFERENCES {p} (k))"))
        .await
        .unwrap();
    step("i64");
    let err = migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect_err("the other schema's FK cannot follow");
    assert!(err.to_string().contains("mr_ps_x_fk"), "{err}");
    let kept: Vec<(i64,)> = rustango::sql::raw_query_pool(
        &format!("SELECT COUNT(*) FROM pg_constraint WHERE conname = 'mr_ps_x_fk'"),
        Vec::new(),
        pool,
    )
    .await
    .unwrap();
    assert_eq!(kept[0].0, 1, "rolled back with its FK");
    exec(pool, &format!("DROP SCHEMA {other} CASCADE"))
        .await
        .unwrap();
    for t in [p, ledger] {
        drop_table(pool, t).await;
    }
}

/// A retyped key's FKs come back as the catalog had them, here with the
/// column of a table no model owns retyped by a RunSQL of the same migration.
async fn retype_replays_unmanaged_fks(pool: &Pool) {
    retyped_key_keeps_fks(pool, "mr_ru", false).await;
}

/// The same for composite FKs on and to the retyped key.
async fn retype_moves_composite_fks(pool: &Pool) {
    retyped_key_keeps_fks(pool, "mr_rc", true).await;
}

async fn retyped_key_keeps_fks(pool: &Pool, prefix: &str, composite: bool) {
    let kind = pool.dialect().kind();
    if kind == rustango::sql::DialectKind::Sqlite {
        return;
    }
    let pg = kind == rustango::sql::DialectKind::Postgres;
    let (p, c, raw) = (
        format!("{prefix}_parent"),
        format!("{prefix}_child"),
        format!("{prefix}_raw"),
    );
    let ledger = format!("{prefix}_ledger");
    let dir = fresh(pool, &[&raw, &c, &p], &ledger).await;
    let with = |k: &str| {
        let f = |name: &str, ty: &str| {
            json!({"name": name, "column": name, "ty": ty, "nullable": false,
                "primary_key": name == "id", "max_length": (ty == "string").then_some(20)})
        };
        let mut key = f("k", k);
        key["unique"] = json!(!composite);
        let mut fk = f("pk", k);
        if !composite {
            fk["fk"] = json!({"kind": "fk", "to": p, "on": "k"});
        }
        let mut fields = vec![f("id", "i64"), fk];
        if composite {
            fields.push(f("b", "i64"));
        }
        let mut child = table(&c, fields);
        if composite {
            child["composite_fks"] =
                json!([{"name": "p", "to": p, "from": ["pk", "b"], "on": ["k", "b"]}]);
        }
        let mut s = json!({"tables": [table(&p, vec![f("id", "i64"), key, f("b", "i64")]), child]});
        if composite {
            s["indexes"] = json!([{"name": format!("{prefix}_key"), "table": p,
                "columns": ["k", "b"], "unique": true}]);
        }
        serde_json::from_value::<rustango::migrate::SchemaSnapshot>(s).expect("snapshot")
    };
    let step = |k: &str| {
        make_migrations_from(dir.path(), &with(k), None)
            .expect("makemigrations")
            .expect("a migration")
    };
    step("string");
    migrate_with_ledger(pool, dir.path(), &ledger)
        .await
        .expect("initial");
    let (cols, b) = if composite {
        ("pk, b", ", b BIGINT NULL")
    } else {
        ("pk", "")
    };
    let on = if composite { "k, b" } else { "k" };
    let deferred = if pg {
        " DEFERRABLE INITIALLY DEFERRED"
    } else {
        ""
    };
    // PG 15+ nulls only the listed columns; the replay must keep the list.
    let set_null = if composite && pg && pg_version(pool).await >= 150_000 {
        "SET NULL (pk)"
    } else {
        "SET NULL"
    };
    exec(
        pool,
        &format!(
            "CREATE TABLE {raw} (id BIGINT PRIMARY KEY, pk VARCHAR(20) NULL{b}, \
             CONSTRAINT {raw}_fk FOREIGN KEY ({cols}) REFERENCES {p} ({on}) \
             ON DELETE {set_null} ON UPDATE CASCADE{deferred})"
        ),
    )
    .await
    .expect("unmanaged FK");
    let defs = if pg {
        pg_fk_defs(pool, &raw).await
    } else {
        Vec::new()
    };
    let mut retype = step("i64");
    retype.forward.push(Operation::Data(DataOp {
        sql: if pg {
            format!("ALTER TABLE {raw} ALTER COLUMN pk TYPE BIGINT USING pk::bigint")
        } else {
            format!("ALTER TABLE {raw} MODIFY pk BIGINT NULL")
        },
        reverse_sql: None,
        reversible: false,
    }));
    write(dir.path(), &retype);
    migrate_with_ledger(pool, dir.path(), &ledger)
        .await
        .unwrap_or_else(|e| panic!("retype on {kind:?}: {e}"));
    if pg {
        assert_eq!(
            pg_fk_defs(pool, &raw).await,
            defs,
            "the unmanaged FK as it was"
        );
    }
    let (one, bad) = if composite {
        ("7, 1", "99, 1")
    } else {
        ("7", "99")
    };
    exec(
        pool,
        &format!("INSERT INTO {p} (id, k, b) VALUES (1, 7, 1)"),
    )
    .await
    .expect("parent");
    exec(
        pool,
        &format!("INSERT INTO {raw} (id, {cols}) VALUES (1, {one})"),
    )
    .await
    .expect("a row the FK takes");
    assert!(
        exec(
            pool,
            &format!("INSERT INTO {raw} (id, {cols}) VALUES (2, {bad})")
        )
        .await
        .is_err(),
        "the unmanaged FK is back on {kind:?}"
    );
    assert!(
        exec(
            pool,
            &format!("INSERT INTO {c} (id, {cols}) VALUES (1, {bad})")
        )
        .await
        .is_err(),
        "the managed FK is back on {kind:?}"
    );
    let pk = || async {
        let r: Vec<(Option<i64>,)> = rustango::sql::raw_query_pool(
            &format!("SELECT pk FROM {raw} WHERE id = 1"),
            Vec::new(),
            pool,
        )
        .await
        .expect("raw row");
        r[0].0
    };
    exec(pool, &format!("UPDATE {p} SET k = 8"))
        .await
        .expect("update");
    assert_eq!(pk().await, Some(8), "ON UPDATE CASCADE kept on {kind:?}");
    exec(pool, &format!("DELETE FROM {p}"))
        .await
        .expect("delete");
    assert_eq!(pk().await, None, "ON DELETE SET NULL kept on {kind:?}");
    for t in [&raw, &c, &p, &ledger] {
        drop_table(pool, t).await;
    }
}

/// A resized FK column keeps an FK no model declares beside its own.
async fn resized_fk_column_keeps_unmanaged_fks(pool: &Pool) {
    if pool.dialect().kind() == rustango::sql::DialectKind::Sqlite {
        return;
    }
    let (p, c, raw) = ("mr_rk_parent", "mr_rk_child", "mr_rk_raw");
    let ledger = "mr_rk_ledger";
    let dir = fresh(pool, &[c, raw, p], ledger).await;
    let with = |max: u32| {
        let id = json!({"name": "id", "column": "id", "ty": "i64", "nullable": false, "primary_key": true});
        let key = json!({"name": "k", "column": "k", "ty": "string", "nullable": false,
            "primary_key": false, "unique": true, "max_length": 20});
        let fk = json!({"name": "pk", "column": "pk", "ty": "string", "nullable": false,
            "primary_key": false, "max_length": max, "fk": {"kind": "fk", "to": p, "on": "k"}});
        snap(vec![
            table(p, vec![id.clone(), key]),
            table(c, vec![id, fk]),
        ])
    };
    let step = |max: u32| {
        make_migrations_from(dir.path(), &with(max), None)
            .expect("makemigrations")
            .expect("a migration")
    };
    step(20);
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect("initial");
    exec(
        pool,
        &format!("CREATE TABLE {raw} (k VARCHAR(20) PRIMARY KEY)"),
    )
    .await
    .unwrap();
    exec(
        pool,
        &format!(
            "ALTER TABLE {c} ADD CONSTRAINT {c}_extra FOREIGN KEY (pk) REFERENCES {raw} (k) \
             ON DELETE CASCADE"
        ),
    )
    .await
    .expect("extra FK");
    step(40);
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("resize on {}: {e}", pool.dialect().name()));
    assert_eq!(
        fk_count(pool, c).await,
        2,
        "both FKs on {}",
        pool.dialect().name()
    );
    exec(
        pool,
        &format!("INSERT INTO {p} (id, k) VALUES (1, 'a'), (2, 'b')"),
    )
    .await
    .unwrap();
    exec(pool, &format!("INSERT INTO {raw} (k) VALUES ('a')"))
        .await
        .unwrap();
    exec(pool, &format!("INSERT INTO {c} (id, pk) VALUES (1, 'a')"))
        .await
        .expect("a row both FKs take");
    assert!(
        exec(pool, &format!("INSERT INTO {c} (id, pk) VALUES (2, 'b')"))
            .await
            .is_err(),
        "the extra FK is back on {}",
        pool.dialect().name()
    );
    exec(pool, &format!("DELETE FROM {raw}")).await.unwrap();
    assert_eq!(
        rows(pool, c).await.unwrap(),
        0,
        "its ON DELETE CASCADE kept"
    );
    for t in [c, raw, p, ledger] {
        drop_table(pool, t).await;
    }
}

/// A renamed FK column keeps an FK no model declares beside its own.
async fn renamed_fk_column_keeps_unmanaged_fks(pool: &Pool) {
    if pool.dialect().kind() == rustango::sql::DialectKind::Sqlite {
        return;
    }
    let (p, c, raw) = ("mr_rn_parent", "mr_rn_child", "mr_rn_raw");
    let ledger = "mr_rn_ledger";
    let dir = fresh(pool, &[c, raw, p], ledger).await;
    let with = |col: &str| {
        let id = json!({"name": "id", "column": "id", "ty": "i64", "nullable": false, "primary_key": true});
        let key = json!({"name": "k", "column": "k", "ty": "string", "nullable": false,
            "primary_key": false, "unique": true, "max_length": 20});
        let fk = json!({"name": col, "column": col, "ty": "string", "nullable": false,
            "primary_key": false, "max_length": 20, "fk": {"kind": "fk", "to": p, "on": "k"}});
        snap(vec![
            table(p, vec![id.clone(), key]),
            table(c, vec![id, fk]),
        ])
    };
    let initial = make_migrations_from(dir.path(), &with("pk"), None)
        .expect("makemigrations")
        .expect("a migration");
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect("initial");
    exec(
        pool,
        &format!("CREATE TABLE {raw} (k VARCHAR(20) PRIMARY KEY)"),
    )
    .await
    .unwrap();
    exec(
        pool,
        &format!(
            "ALTER TABLE {c} ADD CONSTRAINT {c}_extra FOREIGN KEY (pk) REFERENCES {raw} (k) \
             ON DELETE CASCADE"
        ),
    )
    .await
    .expect("extra FK");
    let mig = Migration {
        name: "0002_rename".into(),
        prev: Some(initial.name.clone()),
        snapshot: with("pk2"),
        forward: vec![Operation::Schema(SchemaChange::RenameColumn {
            table: c.into(),
            old_column: "pk".into(),
            new_column: "pk2".into(),
        })],
        ..initial
    };
    write(dir.path(), &mig);
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("rename on {}: {e}", pool.dialect().name()));
    let name = pool.dialect().name();
    assert_eq!(fk_count(pool, c).await, 2, "both FKs on {name}");
    exec(
        pool,
        &format!("INSERT INTO {p} (id, k) VALUES (1, 'a'), (2, 'b')"),
    )
    .await
    .unwrap();
    exec(pool, &format!("INSERT INTO {raw} (k) VALUES ('a')"))
        .await
        .unwrap();
    exec(pool, &format!("INSERT INTO {c} (id, pk2) VALUES (1, 'a')"))
        .await
        .expect("a row both FKs take");
    assert!(
        exec(pool, &format!("INSERT INTO {c} (id, pk2) VALUES (2, 'b')"))
            .await
            .is_err(),
        "the extra FK is back on {name}"
    );
    exec(pool, &format!("DELETE FROM {raw}")).await.unwrap();
    assert_eq!(
        rows(pool, c).await.unwrap(),
        0,
        "its ON DELETE CASCADE kept"
    );
    for t in [c, raw, p, ledger] {
        drop_table(pool, t).await;
    }
}

/// A composite FK a retype moves and a later op of the migration drops
/// stays dropped.
async fn moved_composite_fk_dropped_later_stays_dropped(pool: &Pool) {
    if pool.dialect().kind() == rustango::sql::DialectKind::Sqlite {
        return;
    }
    let (p, c) = ("mr_cd_parent", "mr_cd_child");
    let ledger = "mr_cd_ledger";
    let dir = fresh(pool, &[c, p], ledger).await;
    let with = |k: &str, fk: bool| {
        let f = |name: &str, ty: &str| {
            json!({"name": name, "column": name, "ty": ty, "nullable": false,
                "primary_key": name == "id", "max_length": (ty == "string").then_some(20)})
        };
        let mut child = table(c, vec![f("id", "i64"), f("pk", k), f("b", "i64")]);
        if fk {
            child["composite_fks"] =
                json!([{"name": "p", "to": p, "from": ["pk", "b"], "on": ["k", "b"]}]);
        }
        let mut s =
            json!({"tables": [table(p, vec![f("id", "i64"), f("k", k), f("b", "i64")]), child]});
        s["indexes"] =
            json!([{"name": "mr_cd_key", "table": p, "columns": ["k", "b"], "unique": true}]);
        serde_json::from_value::<rustango::migrate::SchemaSnapshot>(s).expect("snapshot")
    };
    make_migrations_from(dir.path(), &with("string", true), None)
        .expect("makemigrations")
        .expect("a migration");
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect("initial");
    let mut mig = make_migrations_from(dir.path(), &with("i64", false), None)
        .expect("makemigrations")
        .expect("a migration");
    // The drop after the retypes, which move the FK first.
    mig.forward
        .sort_by_key(|op| matches!(op, Operation::Schema(SchemaChange::DropCompositeFk { .. })));
    write(dir.path(), &mig);
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("retype on {}: {e}", pool.dialect().name()));
    assert_eq!(
        fk_count(pool, c).await,
        0,
        "dropped on {}",
        pool.dialect().name()
    );
    exec(
        pool,
        &format!("INSERT INTO {c} (id, pk, b) VALUES (1, 99, 1)"),
    )
    .await
    .expect("no FK left");
    for t in [c, p, ledger] {
        drop_table(pool, t).await;
    }
}

/// A composite FK the rename of its FK column moves off, dropped later in
/// the same migration, stays dropped and the drop is no error.
async fn renamed_fk_column_drops_its_composite_fk(pool: &Pool) {
    let (p, c) = ("mr_fd_org", "mr_fd_member");
    let ledger = "mr_fd_ledger";
    let dir = fresh(pool, &[c, p], ledger).await;
    let with = |org: &str, composite: bool| {
        let f = |name: &str| {
            json!({"name": name, "column": name, "ty": "i64", "nullable": false,
                "primary_key": name == "id"})
        };
        let mut fk = f(org);
        fk["fk"] = json!({"kind": "fk", "to": p, "on": "id"});
        let mut child = table(c, vec![f("id"), fk, f("b")]);
        if composite {
            child["composite_fks"] =
                json!([{"name": "ob", "to": p, "from": [org, "b"], "on": ["id", "b"]}]);
        }
        let mut s = json!({"tables": [table(p, vec![f("id"), f("b")]), child]});
        s["indexes"] =
            json!([{"name": "mr_fd_key", "table": p, "columns": ["id", "b"], "unique": true}]);
        serde_json::from_value::<rustango::migrate::SchemaSnapshot>(s).expect("snapshot")
    };
    let initial = make_migrations_from(dir.path(), &with("org", true), None)
        .expect("makemigrations")
        .expect("a migration");
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect("initial");
    let name = pool.dialect().name();
    assert_eq!(fk_count(pool, c).await, 2, "both FKs on {name}");
    let mig = Migration {
        name: "0002_rename".into(),
        prev: Some(initial.name.clone()),
        snapshot: with("organization", false),
        forward: vec![
            Operation::Schema(SchemaChange::RenameColumn {
                table: c.into(),
                old_column: "org".into(),
                new_column: "organization".into(),
            }),
            Operation::Schema(SchemaChange::DropCompositeFk {
                table: c.into(),
                name: "ob".into(),
            }),
        ],
        ..initial
    };
    write(dir.path(), &mig);
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| panic!("rename and drop on {name}: {e}"));
    assert_eq!(fk_count(pool, c).await, 1, "only the renamed FK on {name}");
    exec(pool, &format!("INSERT INTO {p} (id, b) VALUES (1, 1)"))
        .await
        .unwrap();
    exec(
        pool,
        &format!("INSERT INTO {c} (id, organization, b) VALUES (1, 1, 2)"),
    )
    .await
    .expect("the composite FK is gone");
    assert!(
        exec(
            pool,
            &format!("INSERT INTO {c} (id, organization, b) VALUES (2, 9, 1)")
        )
        .await
        .is_err(),
        "the renamed FK holds on {name}"
    );
    for t in [c, p, ledger] {
        drop_table(pool, t).await;
    }
}

/// PG's `TYPE TEXT` before a string column's retype rewrites nothing:
/// VARCHAR(n) to TEXT keeps the table's file.
async fn pg_varchar_to_text_keeps_its_file(pool: &Pool) {
    if pool.dialect().kind() != rustango::sql::DialectKind::Postgres {
        return;
    }
    let t = "mr_vt_item";
    drop_table(pool, t).await;
    let field = |ty: &str, max: Option<u32>| {
        json!({"name": "x", "column": "x", "ty": ty, "nullable": true,
               "primary_key": false, "max_length": max})
    };
    let id =
        json!({"name": "id", "column": "id", "ty": "i64", "nullable": false, "primary_key": true});
    let before = snap(vec![table(t, vec![id.clone(), field("string", Some(20))])]);
    let after = snap(vec![table(t, vec![id, field("i64", None)])]);
    let changes = rustango::migrate::diff::detect_changes(&before, &after);
    let sql = rustango::migrate::render_changes_between(&changes, &before, &after, pool.dialect())
        .expect("render");
    assert!(sql[0].ends_with("TYPE TEXT"), "{sql:?}");
    exec(
        pool,
        &format!("CREATE TABLE {t} (id BIGINT PRIMARY KEY, x VARCHAR(20))"),
    )
    .await
    .unwrap();
    exec(pool, &format!("INSERT INTO {t} VALUES (1, '7')"))
        .await
        .unwrap();
    let file = || async {
        let r: Vec<(i64,)> = rustango::sql::raw_query_pool(
            &format!("SELECT pg_relation_filenode('{t}')::BIGINT"),
            Vec::new(),
            pool,
        )
        .await
        .expect("filenode");
        r[0].0
    };
    let start = file().await;
    exec(pool, &sql[0]).await.expect("TYPE TEXT");
    assert_eq!(file().await, start, "VARCHAR to TEXT kept the file");
    for stmt in &sql[1..] {
        exec(pool, stmt).await.expect("retype");
    }
    assert_ne!(file().await, start, "the retype rewrote it once");
    drop_table(pool, t).await;
}

fn snap(tables: Vec<Value>) -> rustango::migrate::SchemaSnapshot {
    serde_json::from_value(json!({"tables": tables})).expect("snapshot")
}

fn table(name: &str, fields: Vec<Value>) -> Value {
    json!({"name": name, "model": name, "fields": fields})
}

/// `tables` and `ledger` dropped, and an empty migrations dir.
async fn fresh(pool: &Pool, tables: &[&str], ledger: &str) -> tempfile::TempDir {
    for t in tables.iter().chain([&ledger]) {
        drop_table(pool, t).await;
    }
    tempfile::tempdir().expect("tempdir")
}

fn write(dir: &std::path::Path, mig: &Migration) {
    file::write(&dir.join(format!("{}.json", mig.name)), mig).expect("write migration");
}

async fn exec(pool: &Pool, sql: &str) -> Result<(), String> {
    raw_execute_pool(sql, Vec::new(), pool)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// `name` creating `new` (id + `n`), its snapshot holding `all`; a squash
/// when `replaces` is set.
fn creates(
    name: &str,
    prev: Option<&str>,
    new: &[&str],
    all: &[&str],
    replaces: &[&str],
) -> Migration {
    Migration {
        name: name.into(),
        created_at: "2026-11-05T00:00:00Z".into(),
        prev: prev.map(Into::into),
        atomic: true,
        scope: rustango::migrate::MigrationScope::default(),
        replaces: replaces.iter().map(|s| (*s).to_owned()).collect(),
        merges: Vec::new(),
        snapshot: snap(
            all.iter()
                .map(|t| table(t, vec![id(), col("n", true)]))
                .collect(),
        ),
        forward: new
            .iter()
            .map(|t| Operation::Schema(SchemaChange::CreateTable((*t).into())))
            .collect(),
    }
}

/// `0001_a` + `0002_b`, then `0003_sq` replacing both; the old files kept.
fn squash_chain(a: &str, b: &str) -> [Migration; 3] {
    [
        creates("0001_a", None, &[a], &[a], &[]),
        creates("0002_b", Some("0001_a"), &[b], &[a, b], &[]),
        creates("0003_sq", None, &[a, b], &[a, b], &["0001_a", "0002_b"]),
    ]
}

async fn rows(pool: &Pool, t: &str) -> Result<i64, String> {
    let sql = format!("SELECT COUNT(*) FROM {}", pool.dialect().quote_ident(t));
    rustango::sql::raw_query_pool::<(i64,)>(&sql, Vec::new(), pool)
        .await
        .map(|r| r[0].0)
        .map_err(|e| e.to_string())
}

async fn ledger_rows(pool: &Pool, ledger: &str) -> Vec<String> {
    let sql = format!(
        "SELECT name FROM {} ORDER BY name",
        pool.dialect().quote_ident(ledger)
    );
    rustango::sql::raw_query_pool::<(String,)>(&sql, Vec::new(), pool)
        .await
        .expect("ledger")
        .into_iter()
        .map(|(n,)| n)
        .collect()
}

/// A non-atomic rollback that fails at its second op is recorded: the next
/// rollback is refused instead of running the first op again.
async fn stopped_rollback_is_refused(pool: &Pool) {
    let (t, ledger) = ("mr_ur_t", "mr_ur_ledger");
    let marker = format!("{ledger}_unfinished");
    let dir = fresh(pool, &[t, &marker], ledger).await;
    let data = |sql: &str, reverse: &str| {
        Operation::Data(DataOp {
            sql: sql.into(),
            reverse_sql: Some(reverse.into()),
            reversible: true,
        })
    };
    let mig = |name: &str, prev: Option<&str>, atomic: bool, forward| Migration {
        name: name.into(),
        created_at: "2026-12-12T00:00:00Z".into(),
        prev: prev.map(Into::into),
        atomic,
        scope: rustango::migrate::MigrationScope::default(),
        replaces: Vec::new(),
        merges: Vec::new(),
        snapshot: Default::default(),
        forward,
    };
    write(
        dir.path(),
        &mig(
            "0001_t",
            None,
            true,
            vec![data(
                &format!("CREATE TABLE {t} (n INTEGER NOT NULL)"),
                &format!("DROP TABLE {t}"),
            )],
        ),
    );
    // Rolled back newest first: the second insert's reverse runs, then the
    // first one's fails.
    write(
        dir.path(),
        &mig(
            "0002_fill",
            Some("0001_t"),
            false,
            vec![
                data(
                    &format!("INSERT INTO {t} (n) VALUES (1)"),
                    "DELETE FROM mr_ur_missing",
                ),
                data(
                    &format!("INSERT INTO {t} (n) VALUES (2)"),
                    &format!("DELETE FROM {t} WHERE n = 2"),
                ),
            ],
        ),
    );
    let runner = runner_on(ledger);
    runner.migrate(pool, dir.path()).await.expect("migrate");
    let d = pool.dialect().name();
    let rows = || async {
        rustango::sql::raw_query_pool::<(i64,)>(
            &format!("SELECT COUNT(*) FROM {t}"),
            Vec::new(),
            pool,
        )
        .await
        .unwrap()[0]
            .0
    };
    let err = runner
        .unapply(pool, dir.path(), "0002_fill")
        .await
        .expect_err("the second reverse fails");
    assert!(
        matches!(
            err,
            rustango::migrate::MigrateError::PartiallyApplied { applied: 1, .. }
        ),
        "{d}: {err:?}"
    );
    assert_eq!(rows().await, 1, "{d}");
    let err = runner
        .unapply(pool, dir.path(), "0002_fill")
        .await
        .expect_err("refused");
    assert!(
        matches!(
            err,
            rustango::migrate::MigrateError::RollbackUnfinished {
                applied: 1,
                total: 2,
                ..
            }
        ),
        "{d}: {err:?}"
    );
    assert!(ledger_rows(pool, ledger)
        .await
        .contains(&"0002_fill".to_owned()));
    for x in [t, &marker, ledger] {
        drop_table(pool, x).await;
    }
}

/// An applied squash with its replaced files still on disk: `migrate
/// <replaced>` and `unapply <replaced>` are refused and keep every row.
async fn replaced_targets_are_refused(pool: &Pool) {
    let (a, b, ledger) = ("mr_sq_a", "mr_sq_b", "mr_sq_ledger");
    let dir = fresh(pool, &[a, b], ledger).await;
    for m in squash_chain(a, b) {
        write(dir.path(), &m);
    }
    let runner = rustango::migrate::Builder::default().ledger(ledger);
    runner.migrate(pool, dir.path()).await.expect("migrate");
    assert_eq!(ledger_rows(pool, ledger).await, ["0003_sq"]);
    for t in [a, b] {
        let q = pool.dialect().quote_ident(t);
        exec(pool, &format!("INSERT INTO {q} (n) VALUES (1)"))
            .await
            .unwrap();
    }

    let err = runner
        .migrate_to(pool, dir.path(), "0001_a")
        .await
        .expect_err("a replaced target is refused");
    assert!(err.to_string().contains("0003_sq"), "{err}");
    for verb in ["unapply", "unapply_force"] {
        let res = if verb == "unapply" {
            runner.unapply(pool, dir.path(), "0002_b").await
        } else {
            runner.unapply_force(pool, dir.path(), "0002_b").await
        };
        let err = res.expect_err("a migration not in the ledger is refused");
        assert!(err.to_string().contains("0003_sq"), "{verb}: {err}");
    }
    for t in [a, b] {
        assert_eq!(
            rows(pool, t).await,
            Ok(1),
            "{t} on {}",
            pool.dialect().name()
        );
    }
    assert_eq!(ledger_rows(pool, ledger).await, ["0003_sq"]);
    for t in [b, a, ledger] {
        drop_table(pool, t).await;
    }
}

/// `migrate_embedded` reconciles a squash over the files it replaces.
async fn embedded_squash_reconciles(pool: &Pool) {
    let (a, b, ledger) = ("mr_se_a", "mr_se_b", "mr_se_ledger");
    let _dir = fresh(pool, &[a, b], ledger).await;
    let chain = squash_chain(a, b);
    let json: Vec<(String, String)> = chain
        .iter()
        .map(|m| (m.name.clone(), serde_json::to_string(m).unwrap()))
        .collect();
    let slice = |n: usize| -> Vec<(&str, &str)> {
        json[..n]
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect()
    };
    let runner = rustango::migrate::Builder::default().ledger(ledger);
    runner
        .migrate_embedded(pool, &slice(2))
        .await
        .expect("old files");
    let q = pool.dialect().quote_ident(a);
    exec(pool, &format!("INSERT INTO {q} (n) VALUES (1)"))
        .await
        .unwrap();
    runner
        .migrate_embedded(pool, &slice(3))
        .await
        .unwrap_or_else(|e| panic!("squash on {}: {e}", pool.dialect().name()));
    assert_eq!(ledger_rows(pool, ledger).await, ["0003_sq"]);
    assert_eq!(rows(pool, a).await, Ok(1));
    for t in [b, a, ledger] {
        drop_table(pool, t).await;
    }
}

/// A downgrade refused at its second op ran nothing: the first op's
/// column is still there and the migration still applied.
async fn refused_downgrade_runs_nothing(pool: &Pool) {
    refused_downgrade(pool, "mr_rd_item", true).await;
}

async fn refused_loose_downgrade_runs_nothing(pool: &Pool) {
    refused_downgrade(pool, "mr_rl_item", false).await;
}

async fn refused_downgrade(pool: &Pool, t: &str, atomic: bool) {
    let ledger = format!("{t}_ledger");
    let dir = fresh(pool, &[t], &ledger).await;
    let initial = make_migrations_from(
        dir.path(),
        &snap(vec![table(t, vec![id(), col("req", false)])]),
        None,
    )
    .expect("makemigrations")
    .expect("a migration");
    // Inverted, the AddColumn of `req` comes second, after `z` is dropped.
    let mig = Migration {
        name: "0002_swap".into(),
        prev: Some(initial.name.clone()),
        atomic,
        snapshot: snap(vec![table(t, vec![id(), col("z", true)])]),
        forward: vec![
            Operation::Schema(SchemaChange::DropColumn {
                table: t.into(),
                column: "req".into(),
            }),
            Operation::Schema(SchemaChange::AddColumn {
                table: t.into(),
                column: "z".into(),
            }),
        ],
        ..initial
    };
    write(dir.path(), &mig);
    migrate_with_ledger(pool, dir.path(), &ledger)
        .await
        .expect("migrate");
    // An empty table would take `req` back.
    let q = pool.dialect().quote_ident(t);
    exec(pool, &format!("INSERT INTO {q} (z) VALUES (0)"))
        .await
        .unwrap();
    let err = runner_on(&ledger)
        .accept_data_loss(true)
        .unapply(pool, dir.path(), &mig.name)
        .await
        .expect_err("NOT NULL with no default is refused");
    assert!(err.to_string().contains("NOT NULL"), "{err}");
    exec(pool, &format!("INSERT INTO {q} (z) VALUES (1)"))
        .await
        .unwrap_or_else(|e| panic!("`z` was dropped on {}: {e}", pool.dialect().name()));
    let sql = format!(
        "SELECT COUNT(*) FROM {} WHERE name = '0002_swap'",
        pool.dialect().quote_ident(&ledger)
    );
    let n: Vec<(i64,)> = rustango::sql::raw_query_pool(&sql, Vec::new(), pool)
        .await
        .expect("ledger");
    assert_eq!(n[0].0, 1, "still applied");
    for d in [t, &ledger] {
        drop_table(pool, d).await;
    }
}

/// A builder for a test's own ledger.
fn runner_on(ledger: &str) -> rustango::migrate::Builder {
    rustango::migrate::Builder::default().ledger(Box::leak(ledger.to_owned().into_boxed_str()))
}

/// Rolling back a dropped column would bring it back empty: refused, with
/// nothing run, unless the caller accepts the data loss.
async fn downgrade_over_a_drop_needs_accept_data_loss(pool: &Pool) {
    let (t, ledger) = ("mr_dl_item", "mr_dl_ledger");
    let dir = fresh(pool, &[t], ledger).await;
    let with = |cols: Vec<Value>| {
        make_migrations_from(dir.path(), &snap(vec![table(t, cols)]), None)
            .expect("makemigrations")
            .expect("a migration")
    };
    with(vec![id(), col("gone", true)]);
    let drop = with(vec![id()]);
    assert!(
        drop.forward.iter().any(|op| matches!(
            op,
            Operation::Schema(SchemaChange::DropColumn { column, .. }) if column == "gone"
        )),
        "{:?}",
        drop.forward
    );
    let d = pool.dialect();
    let runner = runner_on(ledger);
    runner.migrate(pool, dir.path()).await.expect("migrate");
    for err in [
        runner.downgrade(pool, dir.path(), 1).await.map(|_| ()),
        runner.downgrade_plan(pool, dir.path(), 1).await.map(|_| ()),
        runner
            .unapply(pool, dir.path(), &drop.name)
            .await
            .map(|_| ()),
    ] {
        match err {
            Err(rustango::migrate::MigrateError::DataLoss { ref lost, .. }) => {
                assert_eq!(lost, &[format!("{t}.gone")], "{}", d.name());
            }
            other => panic!("expected DataLoss on {}: {other:?}", d.name()),
        }
    }
    assert!(ledger_rows(pool, ledger).await.contains(&drop.name));
    let q = d.quote_ident(t);
    // An UPDATE, not a SELECT: SQLite reads an unknown quoted name as a string.
    let set_gone = format!("UPDATE {q} SET {} = NULL", d.quote_ident("gone"));
    exec(pool, &set_gone).await.expect_err("still dropped");
    runner
        .accept_data_loss(true)
        .downgrade(pool, dir.path(), 1)
        .await
        .unwrap_or_else(|e| panic!("accepted on {}: {e}", d.name()));
    exec(pool, &set_gone)
        .await
        .unwrap_or_else(|e| panic!("back on {}: {e}", d.name()));
    assert!(!ledger_rows(pool, ledger).await.contains(&drop.name));
    for x in [t, ledger] {
        drop_table(pool, x).await;
    }
}

/// Fake-initial records a create-only migration over existing tables only
/// when their columns match its snapshot.
async fn fake_initial_checks_the_columns(pool: &Pool) {
    let (t, first, second) = ("mr_fi_item", "mr_fi_ledger", "mr_fi_ledger2");
    let dir = fresh(pool, &[t, second], first).await;
    let mig = make_migrations_from(
        dir.path(),
        &snap(vec![table(t, vec![id(), col("n", false)])]),
        None,
    )
    .expect("makemigrations")
    .expect("a migration");
    let d = pool.dialect();
    // Tables the migration made itself match: faked under another ledger.
    runner_on(first)
        .migrate(pool, dir.path())
        .await
        .expect("migrate");
    let faked = runner_on(second)
        .fake_initial(true)
        .migrate(pool, dir.path())
        .await
        .unwrap_or_else(|e| panic!("matching table on {}: {e}", d.name()));
    assert_eq!(faked.len(), 1);
    assert_eq!(ledger_rows(pool, second).await, [mig.name.clone()]);

    // A file whose snapshot has a column the table lacks: refused, the
    // ledger left as it was.
    let third = "mr_fi_ledger3";
    drop_table(pool, third).await;
    let other = tempfile::tempdir().expect("tempdir");
    make_migrations_from(
        other.path(),
        &snap(vec![table(t, vec![id(), col("n", false), col("m", true)])]),
        None,
    )
    .expect("makemigrations")
    .expect("a migration");
    let err = runner_on(third)
        .fake_initial(true)
        .migrate(pool, other.path())
        .await
        .expect_err("a missing column is refused");
    match &err {
        rustango::migrate::MigrateError::DefinitionMismatch { differences, .. } => {
            assert_eq!(
                differences,
                &[format!("`{t}.m` is missing")],
                "{}",
                d.name()
            );
        }
        other => panic!("expected DefinitionMismatch on {}: {other}", d.name()),
    }
    assert!(ledger_rows(pool, third).await.is_empty());
    drop_table(pool, third).await;
    for x in [t, first, second] {
        drop_table(pool, x).await;
    }
}

/// A unique key over rows that repeat it is refused before any DDL, with
/// the fix in the message; rows with a NULL in the key do not count.
async fn unique_key_over_duplicates_is_refused(pool: &Pool) {
    let t = "mr_uq_grant";
    let ledger = "mr_uq_ledger";
    let dir = fresh(pool, &[t], ledger).await;
    let cols = || vec![id(), col("a", false), col("b", true)];
    let initial = make_migrations_from(dir.path(), &snap(vec![table(t, cols())]), None)
        .expect("makemigrations")
        .expect("a migration");
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect("migrate");
    let q = pool.dialect().quote_ident(t);
    for (a, b) in [("1", "1"), ("1", "1"), ("2", "NULL"), ("2", "NULL")] {
        exec(pool, &format!("INSERT INTO {q} (a, b) VALUES ({a}, {b})"))
            .await
            .unwrap();
    }
    let with_key = serde_json::from_value(json!({
        "tables": [table(t, cols())],
        "indexes": [{"name": "mr_uq_grant_ab", "table": t, "columns": ["a", "b"], "unique": true}],
    }))
    .expect("snapshot");
    let mig = Migration {
        name: "0002_unique".into(),
        prev: Some(initial.name.clone()),
        snapshot: with_key,
        forward: vec![Operation::Schema(SchemaChange::CreateIndex {
            name: "mr_uq_grant_ab".into(),
            table: t.into(),
            columns: vec!["a".into(), "b".into()],
            unique: true,
            method: "btree".into(),
            where_clause: None,
            include: Vec::new(),
        })],
        ..initial
    };
    write(dir.path(), &mig);
    let err = migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .expect_err("duplicates refuse the key");
    let msg = err.to_string();
    assert!(
        msg.contains("mr_uq_grant_ab") && msg.contains("Remove the extra rows"),
        "{} said: {msg}",
        pool.dialect().name()
    );
    // The query in the message runs as given and finds the repeated key.
    let find = msg
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("SELECT"))
        .expect("a query");
    let dups: Vec<(i64, i64, i64)> = rustango::sql::raw_query_pool(find, Vec::new(), pool)
        .await
        .unwrap_or_else(|e| panic!("{find} on {}: {e}", pool.dialect().name()));
    assert_eq!(dups, vec![(1, 1, 2)], "{find}");
    exec(pool, &format!("DELETE FROM {q} WHERE id = 2"))
        .await
        .unwrap();
    migrate_with_ledger(pool, dir.path(), ledger)
        .await
        .unwrap_or_else(|e| {
            panic!(
                "NULLs do not block the key on {}: {e}",
                pool.dialect().name()
            )
        });
    assert!(exec(pool, &format!("INSERT INTO {q} (a, b) VALUES (1, 1)"))
        .await
        .is_err());
    for d in [t, ledger] {
        drop_table(pool, d).await;
    }
}

/// The URL of `pool`'s server, or a fresh SQLite file.
fn url_of(pool: &Pool, file: &std::path::Path) -> String {
    match pool.dialect().kind() {
        rustango::sql::DialectKind::Postgres => Backend::Postgres.url().expect("DATABASE_URL"),
        rustango::sql::DialectKind::Mysql => Backend::MySql.url().expect("MYSQL_TEST_URL"),
        rustango::sql::DialectKind::Sqlite => format!("sqlite://{}?mode=rwc", file.display()),
        _ => unreachable!("unhandled variant"),
    }
}

async fn pool_of(url: &str, max: u32) -> Pool {
    let timeout = std::time::Duration::from_secs(5);
    match url.split(':').next() {
        #[cfg(feature = "postgres")]
        Some("postgres" | "postgresql") => sqlx_pg(url, max, timeout).await,
        #[cfg(feature = "mysql")]
        Some("mysql") => Pool::from(
            rustango::sql::sqlx::mysql::MySqlPoolOptions::new()
                .max_connections(max)
                .acquire_timeout(timeout)
                .connect(url)
                .await
                .expect("connect"),
        ),
        #[cfg(feature = "sqlite")]
        Some("sqlite") => Pool::from(
            rustango::sql::sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(max)
                .acquire_timeout(timeout)
                .connect(url)
                .await
                .expect("connect"),
        ),
        _ => unreachable!("{url}"),
    }
}

#[cfg(feature = "postgres")]
async fn sqlx_pg(url: &str, max: u32, timeout: std::time::Duration) -> Pool {
    Pool::from(
        rustango::sql::sqlx::postgres::PgPoolOptions::new()
            .max_connections(max)
            .acquire_timeout(timeout)
            .connect(url)
            .await
            .expect("connect"),
    )
}

/// A one-connection pool migrates: the lock no longer takes its only connection.
async fn one_connection_pool_migrates(pool: &Pool) {
    let t = "mr_one_item";
    let ledger = "mr_one_ledger";
    let dir = fresh(pool, &[t], ledger).await;
    let db = tempfile::tempdir().expect("tempdir");
    let one = pool_of(&url_of(pool, &db.path().join("one.db")), 1).await;
    make_migrations_from(dir.path(), &snap(vec![table(t, vec![id()])]), None)
        .expect("makemigrations")
        .expect("a migration");
    let ran = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        migrate_with_ledger(&one, dir.path(), ledger),
    )
    .await
    .expect("no hang");
    ran.unwrap_or_else(|e| panic!("one connection on {}: {e}", pool.dialect().name()));
    drop_table(&one, t).await;
    drop_table(&one, ledger).await;
}

/// Two runs at once apply a non-atomic migration once, SQLite included.
async fn concurrent_runs_apply_once(pool: &Pool) {
    let t = "mr_cc_counter";
    let ledger = "mr_cc_ledger";
    let dir = fresh(pool, &[t], ledger).await;
    let db = tempfile::tempdir().expect("tempdir");
    let url = url_of(pool, &db.path().join("cc.db"));
    let (p1, p2) = (pool_of(&url, 5).await, pool_of(&url, 5).await);
    let initial = make_migrations_from(
        dir.path(),
        &snap(vec![table(t, vec![id(), col("n", true)])]),
        None,
    )
    .expect("makemigrations")
    .expect("a migration");
    migrate_with_ledger(&p1, dir.path(), ledger)
        .await
        .expect("initial");
    let q = pool.dialect().quote_ident(t);
    write(
        dir.path(),
        &Migration {
            name: "0002_count".into(),
            prev: Some(initial.name.clone()),
            atomic: false,
            forward: vec![
                Operation::Callback(CallbackOp {
                    name: "mr_slow".into(),
                    reverse_name: None,
                }),
                Operation::Data(DataOp {
                    sql: format!("INSERT INTO {q} (n) VALUES (1)"),
                    reverse_sql: None,
                    reversible: false,
                }),
            ],
            ..initial
        },
    );
    let (r1, r2) = tokio::join!(
        migrate_with_ledger(&p1, dir.path(), ledger),
        migrate_with_ledger(&p2, dir.path(), ledger),
    );
    let name = pool.dialect().kind();
    let n: Vec<(i64,)> =
        rustango::sql::raw_query_pool(&format!("SELECT COUNT(*) FROM {q}"), Vec::new(), &p1)
            .await
            .expect("count");
    assert_eq!(n[0].0, 1, "the RunSQL ran once on {name}");
    let applied = [r1, r2].map(|r| r.unwrap_or_else(|e| panic!("a run on {name}: {e}")));
    assert_eq!(
        applied.iter().map(Vec::len).sum::<usize>(),
        1,
        "{applied:?}"
    );
    drop_table(&p1, t).await;
    drop_table(&p1, ledger).await;
}

/// A SQLite database whose directory refuses the lock file still migrates.
#[cfg(all(feature = "sqlite", unix))]
#[tokio::test]
async fn sqlite_without_a_writable_dir_migrates_unlocked() {
    use std::os::unix::fs::PermissionsExt as _;
    let db = tempfile::tempdir().expect("tempdir");
    let path = db.path().join("ro.db");
    let dir = tempfile::tempdir().expect("tempdir");
    make_migrations_from(
        dir.path(),
        &snap(vec![table("mr_ro_item", vec![id()])]),
        None,
    )
    .expect("makemigrations")
    .expect("a migration");
    let rw = pool_of(&format!("sqlite://{}?mode=rwc", path.display()), 1).await;
    migrate_with_ledger(&rw, dir.path(), "mr_ro_ledger")
        .await
        .expect("initial");
    drop(rw);
    let lock = format!("{}-migrate.lock", path.display());
    let _ = std::fs::remove_file(&lock);
    let mode = |m| std::fs::set_permissions(db.path(), std::fs::Permissions::from_mode(m));
    mode(0o555).expect("read-only dir");
    let ro = pool_of(&format!("sqlite://{}?mode=ro", path.display()), 1).await;
    let ran = migrate_with_ledger(&ro, dir.path(), "mr_ro_ledger").await;
    mode(0o755).expect("writable again");
    assert!(ran
        .expect("nothing pending runs without the lock")
        .is_empty());
}

/// The MySQL URL without its database name.
#[cfg(feature = "mysql")]
fn mysql_url_without_database() -> Option<String> {
    let url = Backend::MySql.url()?;
    let (server, _db) = url.split('?').next()?.rsplit_once('/')?;
    Some(server.to_owned())
}

/// A MySQL URL with no database is refused before the lock: every such
/// pool would share one lock name.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_url_without_a_database_is_refused() {
    let Some(url) = mysql_url_without_database() else {
        eprintln!("skipping: MYSQL_TEST_URL unset");
        return;
    };
    let pool = pool_of(&url, 2).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let err = migrate_with_ledger(&pool, dir.path(), "mr_nodb_ledger")
        .await
        .expect_err("no database");
    assert!(err.to_string().contains("names no database"), "{err}");
}

/// The lock name binds the URL's database, the same name builds that read
/// `DATABASE()` take, so their runs and these still exclude each other.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_lock_name_is_the_one_older_builds_take() {
    let Some(url) = Backend::MySql.url() else {
        eprintln!("skipping: MYSQL_TEST_URL unset");
        return;
    };
    let pool = pool_of(&url, 2).await;
    let (t, ledger) = ("mr_name_item", "mr_name_ledger");
    let dir = fresh(&pool, &[t], ledger).await;
    let initial = make_migrations_from(dir.path(), &snap(vec![table(t, vec![id()])]), None)
        .expect("makemigrations")
        .expect("a migration");
    migrate_with_ledger(&pool, dir.path(), ledger)
        .await
        .expect("initial");
    write(
        dir.path(),
        &Migration {
            name: "0002_slow".into(),
            prev: Some(initial.name.clone()),
            atomic: false,
            forward: vec![Operation::Callback(CallbackOp {
                name: "mr_slow".into(),
                reverse_name: None,
            })],
            ..initial
        },
    );
    let run = tokio::spawn({
        let (pool, dir) = (pool.clone(), dir.path().to_owned());
        async move { migrate_with_ledger(&pool, &dir, ledger).await }
    });
    let mut seen = false;
    for _ in 0..40 {
        let held: Vec<(i64,)> = rustango::sql::raw_query_pool(
            "SELECT IS_USED_LOCK(CONCAT('rustango_migrate_', SHA1(DATABASE()))) IS NOT NULL",
            Vec::new(),
            &pool,
        )
        .await
        .expect("probe");
        if held[0].0 == 1 {
            seen = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    run.await.expect("join").expect("slow run");
    assert!(seen, "the run never held the name `DATABASE()` gives");
    drop_table(&pool, t).await;
    drop_table(&pool, ledger).await;
}

/// A lock connection to a server that never answers gives up like the pool would.
#[cfg(any(feature = "postgres", feature = "mysql"))]
#[tokio::test]
async fn silent_server_fails_the_lock_in_time() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let dir = tempfile::tempdir().expect("tempdir");
    let mut urls = Vec::new();
    #[cfg(feature = "postgres")]
    urls.push(format!("postgres://u:p@127.0.0.1:{port}/db"));
    #[cfg(feature = "mysql")]
    urls.push(format!("mysql://u:p@127.0.0.1:{port}/db"));
    for url in urls {
        let timeout = std::time::Duration::from_secs(1);
        let pool: Pool = match url.split(':').next() {
            #[cfg(feature = "postgres")]
            Some("postgres") => rustango::sql::sqlx::postgres::PgPoolOptions::new()
                .acquire_timeout(timeout)
                .connect_lazy(&url)
                .expect("lazy pool")
                .into(),
            #[cfg(feature = "mysql")]
            Some("mysql") => rustango::sql::sqlx::mysql::MySqlPoolOptions::new()
                .acquire_timeout(timeout)
                .connect_lazy(&url)
                .expect("lazy pool")
                .into(),
            _ => unreachable!(),
        };
        let ran = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            migrate_with_ledger(&pool, dir.path(), "mr_bh_ledger"),
        )
        .await
        .unwrap_or_else(|_| panic!("the lock connect hung on {url}"));
        assert!(ran.is_err(), "{url}");
    }
    drop(listener);
}

tri_dialect_test!(
    setup: no_setup,
    scenarios: [
        a_blocked_alter_gives_up_after_the_lock_timeout,
        a_concurrent_index_waits_out_an_old_transaction,
        a_timed_out_data_op_names_no_table,
        long_index_names_apply,
        referenced_key_widens,
        composite_referenced_key_widens,
        composite_fk_name_on_two_tables,
        composite_fk_drop_finds_the_live_name,
        composite_fk_unapply_after_a_rename,
        composite_fk_drop_takes_its_backing_index,
        composite_fk_drop_keeps_a_declared_index_of_its_name,
        dropped_column_takes_its_check_and_index,
        referenced_key_widens_beside_new_fks,
        referenced_key_widens_its_junction,
        retyped_fk_waits_for_its_key_before_a_rename,
        retyped_fk_waits_for_its_key_before_a_table_rename,
        rollback_after_rename_restores_check_and_partial_index,
        rollback_of_a_renamed_dropped_table_restores_its_check_once,
        unapplying_one_branch_keeps_the_others_column,
        applying_a_branch_keeps_the_others_column,
        refused_downgrade_runs_nothing,
        refused_loose_downgrade_runs_nothing,
        downgrade_over_a_drop_needs_accept_data_loss,
        stopped_rollback_is_refused,
        fake_initial_checks_the_columns,
        replaced_targets_are_refused,
        embedded_squash_reconciles,
        unique_key_over_duplicates_is_refused,
        keys_over_the_mysql_byte_cap_are_refused_up_front,
        one_connection_pool_migrates,
        concurrent_runs_apply_once,
        multi_attribute_alter_keeps_rows,
        pg_varchar_to_text_keeps_its_file,
        string_key_and_its_fk_retype_to_bigint,
        pg_retype_keeps_fks_as_they_were,
        pg_retype_moves_fks_in_their_schema,
        retype_replays_unmanaged_fks,
        retype_moves_composite_fks,
        resized_fk_column_keeps_unmanaged_fks,
        renamed_fk_column_keeps_unmanaged_fks,
        moved_composite_fk_dropped_later_stays_dropped,
        renamed_fk_column_drops_its_composite_fk,
    ]
);
