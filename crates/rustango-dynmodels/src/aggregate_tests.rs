//! Totals and groups, on every backend here.

use std::collections::HashMap;

use super::aggregates::{avg, count, count_all, count_distinct, max, min, sum};
use super::query_tests::{exec, id, insert, live_type, BACKENDS};
use super::*;
use rustango::core::{FieldType as F, Op, SqlValue as V};
use rustango::sql::query_counter::QueryCounter;
use rustango::sql::Pool;
use rustango::testkit::matrix::{drop_table, live_lock};

type Row = HashMap<String, V>;

fn dec(cents: i64) -> V {
    V::Decimal(rust_decimal::Decimal::new(cents, 2))
}

fn text(s: &str) -> V {
    V::String(s.into())
}

/// `row`'s values under `names`, in that order; the row has no others.
fn pick(row: &Row, names: &[&str]) -> Vec<V> {
    assert_eq!(row.len(), names.len(), "{row:?}");
    names.iter().map(|n| row[*n].clone()).collect()
}

fn picks(rows: &[Row], names: &[&str]) -> Vec<Vec<V>> {
    rows.iter().map(|r| pick(r, names)).collect()
}

const COLS: [&str; 8] = [
    "id", "status", "note", "qty", "total", "weight", "paid", "gone_at",
];

/// An orders table without rows, `password_hash` hidden.
async fn orders(pool: &Pool, table: &str) -> DynModel {
    let d = pool.dialect();
    let q = |s: &str| d.quote_ident(s);
    drop_table(pool, table).await;
    let ddl = format!(
        "CREATE TABLE {} ({} BIGINT PRIMARY KEY, {} VARCHAR(20) NULL, {} VARCHAR(40) NULL, {} INTEGER NULL, {} DECIMAL(10,2) NULL, {} {} NULL, {} {} NULL, {} {} NULL, {} VARCHAR(80) NULL, {} {} NULL)",
        q(table),
        q("id"),
        q("status"),
        q("note"),
        q("qty"),
        q("total"),
        q("weight"),
        live_type(d, F::F64),
        q("paid"),
        live_type(d, F::Bool),
        q("meta"),
        live_type(d, F::Json),
        q("password_hash"),
        q("gone_at"),
        live_type(d, F::DateTime),
    );
    exec(pool, &ddl, Vec::new()).await;
    let opts = ReflectOptions::default().soft_delete("gone_at");
    DynModel::reflect_with(&id(table), opts, pool)
        .await
        .unwrap()
}

/// Six live rows: open 10.50 + 2.25, done 100.00 + 5.05, one with NULLs, one draft.
/// A seventh is soft-deleted.
async fn seed(pool: &Pool, table: &str) {
    let gone = V::DateTime(chrono::Utc::now());
    let rows = [
        (
            1,
            text("open"),
            "50% off",
            V::I32(3),
            dec(1050),
            1.0,
            true,
            V::Null,
        ),
        (
            2,
            text("open"),
            "500 off",
            V::I32(4),
            dec(225),
            2.0,
            false,
            V::Null,
        ),
        (
            3,
            text("done"),
            "x",
            V::I32(1),
            dec(10_000),
            4.0,
            true,
            V::Null,
        ),
        (4, text("done"), "x", V::Null, dec(505), 5.0, true, V::Null),
        (5, V::Null, "x", V::I32(2), V::Null, 0.5, false, V::Null),
        (
            6,
            text("draft"),
            "x",
            V::I32(9),
            dec(900),
            0.5,
            false,
            V::Null,
        ),
        (
            7,
            text("open"),
            "x",
            V::I32(99),
            dec(99_900),
            9.0,
            true,
            gone,
        ),
    ];
    for (i, status, note, qty, total, weight, paid, gone) in rows {
        let binds = vec![
            V::I64(i),
            status,
            text(note),
            qty,
            total,
            V::F64(weight),
            V::Bool(paid),
            gone,
        ];
        insert(pool, table, &COLS, binds).await;
    }
}

/// Filters, soft delete, search and a limit narrow the rows as in `count`;
/// `having`, `order_by` and `limit` then work on the groups.
#[tokio::test]
async fn totals_per_group_on_every_backend() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("totals_per_group_on_every_backend");
            continue;
        };
        let m = orders(&pool, "dyn_agg").await;
        seed(&pool, "dyn_agg").await;
        let names = ["status", "orders", "revenue"];
        let per_status = |qs: DynQuerySet| {
            qs.values(&["status"])
                .annotate("orders", count_all())
                .annotate("revenue", sum("total"))
        };

        let big = per_status(m.objects().filter("status__ne", "draft"))
            .having("revenue", Op::Gt, 10_i64)
            .order_by(&[("revenue", true)])
            .limit(10)
            .fetch(&pool)
            .await
            .unwrap();
        let done = vec![text("done"), V::I64(2), dec(10_505)];
        let open = vec![text("open"), V::I64(2), dec(1275)];
        assert_eq!(picks(&big, &names), [done.clone(), open.clone()], "{b:?}");

        // NULL is one group, and the smallest value.
        let null = vec![V::Null, V::I64(1), V::Null];
        let draft = vec![text("draft"), V::I64(1), dec(900)];
        for (key, up) in [
            ("status", [&null, &done, &draft, &open]),
            ("revenue", [&null, &draft, &open, &done]),
        ] {
            let sorted = |desc| {
                let all = per_status(m.objects()).order_by(&[(key, desc)]);
                all.fetch(&pool)
            };
            let mut want: Vec<_> = up.into_iter().cloned().collect();
            assert_eq!(
                picks(&sorted(false).await.unwrap(), &names),
                want,
                "{b:?} {key}"
            );
            want.reverse();
            assert_eq!(
                picks(&sorted(true).await.unwrap(), &names),
                want,
                "{b:?} {key}"
            );
        }
        // An order set before the totals sorts them too, unless they have their own.
        for (qs, mut want) in [
            (
                m.objects().order_by_asc("status"),
                [&null, &done, &draft, &open],
            ),
            (
                m.objects().order_by_desc("status"),
                [&open, &draft, &done, &null],
            ),
        ] {
            let sorted = per_status(qs.clone()).fetch(&pool).await.unwrap();
            assert_eq!(picks(&sorted, &names), want.map(Clone::clone), "{b:?}");
            want = [&null, &draft, &open, &done];
            let own = per_status(qs).order_by(&[("revenue", false)]);
            let own = own.fetch(&pool).await.unwrap();
            assert_eq!(picks(&own, &names), want.map(Clone::clone), "{b:?}");
        }
        let second = per_status(m.objects())
            .order_by(&[("orders", true), ("status", true)])
            .offset(1)
            .limit(1)
            .fetch(&pool)
            .await
            .unwrap();
        assert_eq!(
            picks(&second, &names),
            [done.clone()],
            "{b:?}: page of groups"
        );

        // The rows are narrowed first: a search, then a limit.
        let found = per_status(m.objects().search(&["note"], "50%"));
        let want = vec![text("open"), V::I64(1), dec(1050)];
        assert_eq!(
            picks(&found.fetch(&pool).await.unwrap(), &names),
            [want],
            "{b:?}"
        );
        let last_two = m.objects().order_by_desc("id").limit(2).aggregate();
        let last_two = last_two.annotate("n", sum("qty")).fetch(&pool).await;
        assert_eq!(picks(&last_two.unwrap(), &["n"]), [[V::I64(11)]], "{b:?}");

        // Two group columns, and a transaction.
        let mut tx = rustango::sql::transaction_pool(&pool).await.unwrap();
        let pairs = m
            .objects()
            .filter("status", "open")
            .values(&["status"])
            .group_by("paid")
            .annotate("n", count_all())
            .order_by(&[("paid", false)])
            .fetch_on(&mut tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let row = |paid| vec![text("open"), V::Bool(paid), V::I64(1)];
        assert_eq!(
            picks(&pairs, &["status", "paid", "n"]),
            [row(false), row(true)],
            "{b:?}"
        );
        drop_table(&pool, "dyn_agg").await;
    }
}

/// One row for the whole set, one type per total everywhere, and an empty
/// set gives counts of 0 and NULL for the rest.
#[tokio::test]
async fn totals_have_one_type_on_every_backend() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("totals_have_one_type_on_every_backend");
            continue;
        };
        let m = orders(&pool, "dyn_agt").await;
        let names = [
            "n",
            "n_qty",
            "n_meta",
            "kinds",
            "qty",
            "money",
            "kg",
            "avg_qty",
            "avg_money",
            "lo",
            "hi",
            "hi_money",
            "last",
        ];
        let all = || {
            m.objects()
                .aggregate()
                .annotate("n", count_all())
                .annotate("n_qty", count("qty"))
                .annotate("n_meta", count("meta"))
                .annotate("kinds", count_distinct("status"))
                .annotate("qty", sum("qty"))
                .annotate("money", sum("total"))
                .annotate("kg", sum("weight"))
                .annotate("avg_qty", avg("qty"))
                .annotate("avg_money", avg("total"))
                .annotate("lo", min("qty"))
                .annotate("hi", max("weight"))
                .annotate("hi_money", max("total"))
                .annotate("last", max("status"))
        };
        let empty = all().fetch(&pool).await.unwrap();
        let mut want = vec![V::I64(0); 4];
        want.extend(vec![V::Null; 9]);
        assert_eq!(picks(&empty, &names), [want], "{b:?}: empty table");
        let groups = m.objects().values(&["status"]).annotate("n", count_all());
        assert!(groups.fetch(&pool).await.unwrap().is_empty(), "{b:?}");

        seed(&pool, "dyn_agt").await;
        let rows = all().fetch(&pool).await.unwrap();
        let mut got = pick(&rows[0], &names);
        let avg_money = got.remove(8);
        let want = vec![
            V::I64(6),
            V::I64(5),
            V::I64(0),
            V::I64(3),
            V::I64(19),
            dec(12_680),
            V::F64(13.0),
            V::F64(3.8),
            V::I64(1),
            V::F64(5.0),
            dec(10_000),
            text("open"),
        ];
        assert_eq!(got, want, "{b:?}");
        let V::F64(x) = avg_money else {
            panic!("{b:?}: {avg_money:?}");
        };
        assert!((x - 25.36).abs() < 1e-9, "{b:?}: {x}");

        let above = |v: V| {
            let some = m.objects().values(&["status"]).annotate("a", avg("total"));
            some.having("a", Op::Gte, v).fetch(&pool)
        };
        assert_eq!(above(V::I32(9)).await.unwrap().len(), 2, "{b:?}");
        assert_eq!(above(dec(905)).await.unwrap().len(), 1, "{b:?}");

        // A decimal compares as a number, also where it is bound as text.
        for (op, v, n) in [
            (Op::Eq, dec(1275), 1),
            (Op::Ne, dec(1275), 2),
            (Op::Lt, dec(1275), 1),
            (Op::Gte, dec(1275), 2),
            (Op::In, V::List(vec![dec(900), dec(10_505)]), 2),
        ] {
            let some = m.objects().values(&["status"]).annotate("t", sum("total"));
            let got = some.having("t", op, v).fetch(&pool).await.unwrap();
            assert_eq!(got.len(), n, "{b:?} {op:?}");
        }
        drop_table(&pool, "dyn_agt").await;
    }
}

/// A group value has its column's kind everywhere: a bool is no number, a
/// UUID and a date are no text.
#[tokio::test]
async fn group_values_keep_their_kind() {
    let _g = live_lock().lock().await;
    let day = |d| chrono::NaiveDate::from_ymd_opt(2026, 1, d).unwrap();
    let at = |d| day(d).and_hms_opt(10 + d, 11, 12).unwrap();
    let kinds = |n: u8| {
        let d = u32::from(n);
        [
            ("flag", F::Bool, V::Bool(n == 2)),
            ("day", F::Date, V::Date(day(d))),
            ("clock", F::Time, V::Time(at(d).time())),
            ("made", F::DateTime, V::DateTime(at(d).and_utc())),
            ("u", F::Uuid, V::Uuid(uuid::Uuid::from_u128(u128::from(n)))),
            ("small", F::I16, V::I64(n.into())),
            ("half", F::F32, V::F64(f64::from(n) + 0.5)),
            ("big", F::I64, V::I64(n.into())),
            ("price", F::Decimal, dec(i64::from(n) * 100 + 50)),
            ("name", F::String, text(&format!("n{n}"))),
        ]
    };
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("group_values_keep_their_kind");
            continue;
        };
        let d = pool.dialect();
        let mut ddl = format!(
            "CREATE TABLE {} ({} BIGINT PRIMARY KEY",
            d.quote_ident("dyn_agk"),
            d.quote_ident("id")
        );
        for (col, ty, _) in kinds(1) {
            let live = match ty {
                F::Decimal => "DECIMAL(10,2)".to_owned(),
                F::String => "VARCHAR(20)".to_owned(),
                ty => live_type(d, ty),
            };
            ddl += &format!(", {} {live} NULL", d.quote_ident(col));
        }
        drop_table(&pool, "dyn_agk").await;
        exec(&pool, &(ddl + ")"), Vec::new()).await;
        for (key, n) in [(1, 1), (2, 1), (3, 2)] {
            let mut cols = vec!["id"];
            let mut binds = vec![V::I64(key)];
            for (col, _, v) in kinds(n) {
                cols.push(col);
                binds.push(v);
            }
            insert(&pool, "dyn_agk", &cols, binds).await;
        }
        // MySQL has no UUID type: its CHAR(36) is text until the options say more.
        let opts = ReflectOptions::default().ty("u", F::Uuid);
        let m = DynModel::reflect_with(&id("dyn_agk"), opts, &pool)
            .await
            .unwrap();
        for ((col, ty, one), (_, _, two)) in kinds(1).into_iter().zip(kinds(2)) {
            let rows = m
                .objects()
                .values(&[col])
                .annotate("n", count_all())
                .annotate("different", count_distinct(col))
                .order_by(&[("n", true)])
                .fetch(&pool)
                .await
                .unwrap_or_else(|e| panic!("{b:?} {col}: {e}"));
            let want = [
                [one.clone(), V::I64(2), V::I64(1)],
                [two.clone(), V::I64(1), V::I64(1)],
            ];
            assert_eq!(picks(&rows, &[col, "n", "different"]), want, "{b:?} {col}");
            if matches!(ty, F::Bool | F::Uuid) {
                continue;
            }
            let ends = m.objects().aggregate();
            let ends = ends.annotate("lo", min(col)).annotate("hi", max(col));
            let ends = ends.fetch(&pool).await.unwrap();
            assert_eq!(picks(&ends, &["lo", "hi"]), [[one, two]], "{b:?} {col}");
        }
        drop_table(&pool, "dyn_agk").await;
    }
}

/// An alias may be the name of a column that is not in the result: the
/// total still reads, filters and orders by its own column.
#[tokio::test]
async fn an_alias_may_be_a_column_name() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("an_alias_may_be_a_column_name");
            continue;
        };
        let m = orders(&pool, "dyn_aga").await;
        seed(&pool, "dyn_aga").await;
        // `total` is the count, and `qty` the sum of `total`.
        let rows = m
            .objects()
            .filter("status__isnull", false)
            .values(&["status"])
            .annotate("total", count_all())
            .annotate("qty", sum("total"))
            .having("total", Op::Lte, 2_i64)
            .having("qty", Op::Between, V::List(vec![dec(900), dec(1275)]))
            .order_by(&[("total", false), ("qty", false)])
            .fetch(&pool)
            .await
            .unwrap();
        let want = [
            [text("draft"), V::I64(1), dec(900)],
            [text("open"), V::I64(2), dec(1275)],
        ];
        assert_eq!(picks(&rows, &["status", "total", "qty"]), want, "{b:?}");

        let text_total = |op, v: V| {
            let q = m
                .objects()
                .values(&["paid"])
                .annotate("status", max("status"));
            q.having("status", op, v).fetch(&pool)
        };
        for (op, v, n) in [
            (Op::Eq, text("open"), 2),
            (Op::Like, text("op%"), 2),
            (Op::In, V::List(vec![text("done")]), 0),
            (Op::IsNull, V::Bool(false), 2),
        ] {
            let got = text_total(op, v).await.unwrap();
            assert_eq!(got.len(), n, "{b:?} {op:?}");
        }
        drop_table(&pool, "dyn_aga").await;
    }
}

/// A sum past 64 bits and a cell that does not read are errors, never a
/// wrong number or NULL.
#[tokio::test]
async fn a_total_that_does_not_fit_is_an_error() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("a_total_that_does_not_fit_is_an_error");
            continue;
        };
        let d = pool.dialect();
        let q = |s: &str| d.quote_ident(s);
        drop_table(&pool, "dyn_agx").await;
        let ddl = format!(
            "CREATE TABLE {} ({} BIGINT PRIMARY KEY, {} BIGINT NOT NULL, {} DECIMAL(38,2) NULL)",
            q("dyn_agx"),
            q("id"),
            q("n"),
            q("d"),
        );
        exec(&pool, &ddl, Vec::new()).await;
        let row = |key: i64, n: i64| vec![V::I64(key), V::I64(n)];
        insert(&pool, "dyn_agx", &["id", "n"], row(1, i64::MAX - 1)).await;
        let m = DynModel::reflect(&id("dyn_agx"), &pool).await.unwrap();
        let total = |col| {
            let t = m.objects().aggregate().annotate("t", sum(col));
            t.fetch(&pool)
        };
        let got = total("n").await.unwrap();
        assert_eq!(picks(&got, &["t"]), [[V::I64(i64::MAX - 1)]], "{b:?}");
        insert(&pool, "dyn_agx", &["id", "n"], row(2, 1)).await;
        let got = total("n").await.unwrap();
        assert_eq!(
            picks(&got, &["t"]),
            [[V::I64(i64::MAX)]],
            "{b:?}: it still fits"
        );
        insert(&pool, "dyn_agx", &["id", "n"], row(3, 1)).await;
        let past = total("n").await;
        assert!(
            matches!(past, Err(DynModelError::Exec(_))),
            "{b:?}: {past:?}"
        );

        // Past what a `Decimal` holds.
        let big = "9".repeat(36);
        let sql = format!(
            "UPDATE {} SET {} = {big} WHERE {} = 1",
            q("dyn_agx"),
            q("d"),
            q("id")
        );
        exec(&pool, &sql, Vec::new()).await;
        let e = total("d").await.expect_err("an unreadable total");
        assert!(
            e.to_string().contains("\"t\""),
            "{b:?}: names the alias: {e}"
        );
        let groups = m.objects().values(&["d"]).annotate("n", count_all());
        let groups = groups.fetch(&pool).await;
        assert!(
            matches!(groups, Err(DynModelError::Exec(_))),
            "{b:?}: {groups:?}"
        );
        drop_table(&pool, "dyn_agx").await;
    }
}

/// What cannot be totalled is refused when the query is built.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn bad_totals_are_refused_before_any_sql() {
    use DynModelError as E;
    let pool = rustango::testkit::matrix::Backend::Sqlite
        .pool()
        .await
        .unwrap();
    let m = orders(&pool, "dyn_agr").await;
    let one = || m.objects().aggregate().annotate("n", count_all());
    let by = |c: &str| m.objects().values(&[c]).annotate("n", count_all());
    let of = |t: DynAggregate| m.objects().aggregate().annotate("t", t);
    let hidden = "password_hash";

    for (what, q) in [
        ("group", by(hidden)),
        ("count", of(count(hidden))),
        ("distinct", of(count_distinct(hidden))),
        ("min", of(min(hidden))),
        ("max", of(max(hidden))),
        (
            "filter",
            m.objects()
                .filter(hidden, "x")
                .aggregate()
                .annotate("n", count_all()),
        ),
    ] {
        let got = q.compile();
        assert!(
            matches!(got, Err(E::CredentialField { .. })),
            "{what}: {got:?}"
        );
    }
    let open = m.objects().with_secrets().values(&[hidden]);
    assert!(open.annotate("n", max(hidden)).compile().is_ok());

    for q in [by("nope"), of(sum("nope")), of(count("nope"))] {
        let got = q.compile();
        assert!(matches!(got, Err(E::UnknownField { .. })), "{got:?}");
    }
    for q in [
        by("meta"),
        of(sum("status")),
        of(avg("paid")),
        of(sum("gone_at")),
        of(max("paid")),
        of(min("meta")),
        of(count_distinct("meta")),
    ] {
        let got = q.compile();
        assert!(matches!(got, Err(E::NotFilterable { .. })), "{got:?}");
    }
    for alias in ["", "a b", "1st", "x\"; --"] {
        let got = m
            .objects()
            .aggregate()
            .annotate(alias, count_all())
            .compile();
        assert!(
            matches!(got, Err(E::InvalidName { .. })),
            "{alias}: {got:?}"
        );
    }
    for q in [one().limit(-1), one().offset(-1)] {
        let got = q.compile();
        assert!(matches!(got, Err(E::Query(_))), "{got:?}");
    }

    let why = |q: DynAggregateBuilder| match q.compile() {
        Err(E::Totals { why, .. }) => why,
        other => panic!("{other:?}"),
    };
    let none = m.objects().values(&[]).annotate("n", count_all());
    assert_eq!(why(none), TotalsError::NoGroupColumn);
    assert_eq!(why(m.objects().values(&["status"])), TotalsError::NoTotal);
    assert_eq!(why(m.objects().aggregate()), TotalsError::NoTotal);
    let twice = |name: &str| TotalsError::DuplicateName { name: name.into() };
    assert_eq!(why(one().annotate("n", sum("qty"))), twice("n"));
    assert_eq!(
        why(by("status").annotate("status", sum("qty"))),
        twice("status")
    );
    assert_eq!(why(by("status").group_by("status")), twice("status"));
    for key in ["qty", "nope", hidden] {
        let want = TotalsError::UnknownOrderKey { key: key.into() };
        assert_eq!(why(by("status").order_by(&[(key, false)])), want);
    }
    // So is an order of the queryset the result cannot follow.
    let before = m.objects().order_by_desc("qty");
    let want = TotalsError::UnknownOrderKey { key: "qty".into() };
    for q in [before.clone().values(&["status"]), before.aggregate()] {
        assert_eq!(why(q.annotate("n", count_all())), want);
    }
    for alias in ["status", "nope", hidden] {
        let want = TotalsError::UnknownAlias {
            alias: alias.into(),
        };
        assert_eq!(why(by("status").having(alias, Op::Eq, "x")), want);
    }
    for (op, v) in [
        (Op::Gt, text("3")),
        (Op::Gt, V::Null),
        (Op::In, V::I64(3)),
        (Op::Between, V::List(vec![V::I64(1)])),
        (Op::Like, text("3%")),
        (Op::IsDistinctFrom, V::I64(3)),
    ] {
        let want = TotalsError::Having {
            alias: "n".into(),
            op,
            total: F::I64,
        };
        assert_eq!(why(one().having("n", op, v)), want);
    }

    let (got, n) = QueryCounter::scope(async {
        let got = of(sum("status")).fetch(&pool).await;
        (got, QueryCounter::current())
    })
    .await;
    assert!(got.is_err());
    assert_eq!(n, 0);
    drop_table(&pool, "dyn_agr").await;
}

/// Two tenants with one table name: each total reads its own rows, and a
/// model refuses the other pool.
#[tokio::test]
async fn totals_stay_in_their_tenant() {
    let _g = live_lock().lock().await;
    for p in super::fixture::pairs("totals_stay_in_their_tenant").await {
        for pool in &p.ddl {
            let d = pool.dialect();
            let ddl = format!(
                "CREATE TABLE {} ({} BIGINT PRIMARY KEY, {} VARCHAR(20) NOT NULL)",
                d.quote_ident("dyn_agp"),
                d.quote_ident("id"),
                d.quote_ident("name"),
            );
            exec(pool, &ddl, Vec::new()).await;
        }
        for (pool, other, name, n) in [(&p.a, &p.b, "a", 1_i64), (&p.b, &p.a, "b", 3)] {
            let m = DynModel::reflect(&id("dyn_agp"), pool).await.unwrap();
            for key in 1..=n {
                let row = serde_json::json!({"id": key, "name": name});
                m.insert(row.as_object().unwrap(), pool).await.unwrap();
            }
            let per_name = || {
                let q = m.objects().values(&["name"]).annotate("n", count_all());
                q.having("n", Op::Gt, 0_i64).order_by(&[("name", false)])
            };
            let rows = per_name().fetch(pool).await.unwrap();
            assert_eq!(
                picks(&rows, &["name", "n"]),
                [[text(name), V::I64(n)]],
                "{}",
                p.label
            );
            let (got, sent) = QueryCounter::scope(async {
                let got = per_name().fetch(other).await;
                (got, QueryCounter::current())
            })
            .await;
            assert!(
                matches!(got, Err(DynModelError::WrongTarget { .. })),
                "{}",
                p.label
            );
            assert_eq!(sent, 0, "{}", p.label);
        }
        for pool in &p.ddl {
            drop_table(pool, "dyn_agp").await;
        }
    }
}
