//! A live column's type as a [`FieldType`], per dialect, from the catalog's
//! own type facts (not the normalised text `norm_type` compares).

use crate::core::{ArrayElem, DecimalSpec, FieldType, RangeElem};
use crate::sql::DialectKind;

/// Type facts the catalog reads beside `raw_type`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TypeFacts {
    /// PG `typname` (the element's for an array), MySQL `DATA_TYPE`
    /// (`json` for MariaDB JSON), SQLite the declared type.
    pub name: String,
    /// PG `atttypmod`; `-1` when none.
    pub typmod: i32,
    /// PG array dimensions; `0` for a scalar.
    pub dims: i32,
    /// PG enum, domain, composite or pseudo type.
    pub user_defined: bool,
}

/// PG type facts over `pg_attribute a`, in [`pg_facts`] order; needs [`PG_FACTS_JOIN`].
pub(crate) const PG_FACTS: &str =
    "(CASE WHEN t.typcategory = 'A' THEN e.typname ELSE t.typname END)::text, \
     a.atttypmod::int8, (CASE WHEN t.typcategory = 'A' THEN GREATEST(a.attndims, 1) ELSE 0 END)::int8, \
     (COALESCE(e.typtype, t.typtype) NOT IN ('b', 'r'))::int::int8";

pub(crate) const PG_FACTS_JOIN: &str = "JOIN pg_type t ON t.oid = a.atttypid \
     LEFT JOIN pg_type e ON t.typcategory = 'A' AND e.oid = t.typelem";

/// [`TypeFacts`] from the [`PG_FACTS`] columns.
pub(crate) fn pg_facts(name: String, typmod: i64, dims: i64, user_defined: i64) -> TypeFacts {
    TypeFacts {
        name,
        typmod: i32::try_from(typmod).unwrap_or(-1),
        dims: i32::try_from(dims).unwrap_or(i32::MAX),
        user_defined: user_defined == 1,
    }
}

/// Whether a SQLite key column of this type takes its number from the rowid:
/// only a lone `INTEGER`, spelled so, does. `INT` does not.
#[cfg(feature = "sqlite")]
pub(crate) fn is_rowid(declared: &str, pk_columns: usize) -> bool {
    pk_columns == 1 && declared.eq_ignore_ascii_case("INTEGER")
}

/// Why a mapped column is never written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadOnly {
    /// PG `timestamp`: read as UTC, but a write depends on the session TimeZone.
    NaiveTimestamp,
    /// PG `json`: filters and writes bind `jsonb`.
    PgJson,
}

/// A live column as the ORM sees it.
#[cfg_attr(not(feature = "_dynmodels"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mapped {
    pub ty: FieldType,
    pub max_length: Option<u32>,
    pub decimal: Option<DecimalSpec>,
    /// MySQL `enum(...)` values, case kept.
    pub choices: Vec<String>,
    pub case_insensitive: bool,
    pub read_only: Option<ReadOnly>,
    /// MySQL unsigned integer, held in the next wider signed type.
    pub unsigned: bool,
}

impl Mapped {
    fn of(ty: FieldType) -> Self {
        Self {
            ty,
            max_length: None,
            decimal: None,
            choices: Vec::new(),
            case_insensitive: false,
            read_only: None,
            unsigned: false,
        }
    }
}

/// The column's [`Mapped`] type; `None` when the ORM cannot carry it.
pub(crate) fn field_type_of(
    kind: DialectKind,
    raw_type: &str,
    facts: &TypeFacts,
) -> Option<Mapped> {
    match kind {
        DialectKind::Postgres => pg(raw_type, facts),
        DialectKind::Mysql => my(raw_type, facts),
        DialectKind::Sqlite => lite(raw_type),
    }
}

#[cfg_attr(not(feature = "_dynmodels"), allow(dead_code))]
/// Whether a column of this live type can hold `ty`: its mapped type, or
/// a storage that `ty` is written to on this dialect.
pub(crate) fn compatible(
    kind: DialectKind,
    raw_type: &str,
    facts: &TypeFacts,
    ty: FieldType,
) -> bool {
    let Some(m) = field_type_of(kind, raw_type, facts) else {
        return false;
    };
    if m.ty == ty {
        return true;
    }
    use FieldType as F;
    match (kind, m.ty, ty) {
        (DialectKind::Sqlite, F::String, F::DateTime | F::Date | F::Time | F::Uuid | F::Json)
        | (DialectKind::Sqlite, F::I64, F::I16 | F::I32 | F::Bool)
        | (DialectKind::Sqlite, F::F64, F::F32) => true,
        (DialectKind::Mysql, F::String, F::Uuid) => {
            facts.name.eq_ignore_ascii_case("uuid") || raw_type.eq_ignore_ascii_case("char(36)")
        }
        (DialectKind::Mysql, F::String, F::Json) => facts.name.eq_ignore_ascii_case("longtext"),
        _ => false,
    }
}

/// The text inside the first `(...)`.
fn args(raw: &str) -> Option<&str> {
    let open = raw.find('(')?;
    let close = raw[open..].find(')')? + open;
    Some(raw[open + 1..close].trim())
}

/// `p, s` (or `p`) as a spec the ORM takes; `None` past 28 digits.
fn decimal_args(raw: &str) -> Option<DecimalSpec> {
    let a = args(raw)?;
    let mut it = a.split(',').map(|n| n.trim().parse::<u32>());
    let p = it.next()?.ok()?;
    let s = it.next().map_or(Ok(0), |s| s).ok()?;
    ((1..=DecimalSpec::MAX_DIGITS).contains(&p) && s <= p).then(|| DecimalSpec::new(p, s))
}

fn pg(raw: &str, f: &TypeFacts) -> Option<Mapped> {
    use FieldType as F;
    if f.user_defined {
        return None;
    }
    if f.dims > 0 {
        let elem = match f.name.as_str() {
            "text" => ArrayElem::Text,
            "int4" => ArrayElem::Int,
            "int8" => ArrayElem::BigInt,
            _ => return None,
        };
        return (f.dims == 1).then(|| Mapped::of(F::Array(elem)));
    }
    let read_only = |ty, why| Mapped {
        read_only: Some(why),
        ..Mapped::of(ty)
    };
    Some(match f.name.as_str() {
        "bool" => Mapped::of(F::Bool),
        "int2" => Mapped::of(F::I16),
        "int4" => Mapped::of(F::I32),
        "int8" => Mapped::of(F::I64),
        "float4" => Mapped::of(F::F32),
        "float8" => Mapped::of(F::F64),
        "numeric" => Mapped {
            decimal: decimal_args(raw),
            ..Mapped::of(F::Decimal)
        },
        "varchar" | "bpchar" => Mapped {
            max_length: u32::try_from(f.typmod - 4).ok(),
            ..Mapped::of(F::String)
        },
        "text" => Mapped::of(F::String),
        "citext" => Mapped {
            case_insensitive: true,
            ..Mapped::of(F::String)
        },
        "uuid" => Mapped::of(F::Uuid),
        "jsonb" => Mapped::of(F::Json),
        "json" => read_only(F::Json, ReadOnly::PgJson),
        "timestamptz" => Mapped::of(F::DateTime),
        "timestamp" => read_only(F::DateTime, ReadOnly::NaiveTimestamp),
        "date" => Mapped::of(F::Date),
        "time" => Mapped::of(F::Time),
        "bytea" => Mapped::of(F::Binary),
        "int4range" => Mapped::of(F::Range(RangeElem::Int)),
        "int8range" => Mapped::of(F::Range(RangeElem::BigInt)),
        "numrange" => Mapped::of(F::Range(RangeElem::Numeric)),
        "daterange" => Mapped::of(F::Range(RangeElem::Date)),
        "tstzrange" => Mapped::of(F::Range(RangeElem::DateTime)),
        "hstore" => Mapped::of(F::HStore),
        "vector" => Mapped::of(F::Vector(u32::try_from(f.typmod).unwrap_or(0))),
        "geometry" => Mapped::of(F::Geometry(point_srid(raw)?)),
        _ => return None,
    })
}

/// `geometry(Point[,srid])` → the SRID; any other subtype is `None`.
fn point_srid(raw: &str) -> Option<u32> {
    let a = args(raw)?;
    let mut it = a.split(',').map(str::trim);
    if !it.next()?.eq_ignore_ascii_case("point") {
        return None;
    }
    it.next().map_or(Some(0), |s| s.parse().ok())
}

fn my(raw: &str, f: &TypeFacts) -> Option<Mapped> {
    use FieldType as F;
    let col = raw.to_ascii_lowercase();
    let unsigned = col.split_whitespace().any(|w| w == "unsigned");
    let int = |signed, wider| Mapped {
        unsigned,
        ..Mapped::of(if unsigned { wider } else { signed })
    };
    Some(match f.name.to_ascii_lowercase().as_str() {
        "tinyint" if !unsigned && args(&col) == Some("1") => Mapped::of(F::Bool),
        "tinyint" => int(F::I16, F::I16),
        "smallint" => int(F::I16, F::I32),
        "mediumint" => int(F::I32, F::I32),
        "int" | "integer" => int(F::I32, F::I64),
        // Above `i64::MAX` an unsigned BIGINT fails to decode.
        "bigint" => int(F::I64, F::I64),
        "float" => Mapped::of(F::F32),
        "double" | "real" => Mapped::of(F::F64),
        "decimal" | "numeric" => Mapped {
            decimal: decimal_args(&col),
            ..Mapped::of(F::Decimal)
        },
        "char" | "varchar" => Mapped {
            max_length: args(&col).and_then(|n| n.parse().ok()),
            ..Mapped::of(F::String)
        },
        "tinytext" | "text" | "mediumtext" | "longtext" | "uuid" => Mapped::of(F::String),
        "enum" => Mapped {
            choices: enum_values(raw)?,
            ..Mapped::of(F::String)
        },
        "json" => Mapped::of(F::Json),
        "datetime" | "timestamp" => Mapped::of(F::DateTime),
        "date" => Mapped::of(F::Date),
        "time" => Mapped::of(F::Time),
        "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob" => {
            Mapped::of(F::Binary)
        }
        _ => return None,
    })
}

/// `enum('A','it''s')` → `["A", "it's"]`, case kept.
fn enum_values(raw: &str) -> Option<Vec<String>> {
    let open = raw.find('(')?;
    let body = raw[open + 1..].strip_suffix(')')?;
    let mut out = Vec::new();
    let mut chars = body.chars().peekable();
    loop {
        if chars.next()? != '\'' {
            return None;
        }
        let mut v = String::new();
        loop {
            match chars.next()? {
                '\'' if chars.peek() == Some(&'\'') => {
                    chars.next();
                    v.push('\'');
                }
                '\'' => break,
                c => v.push(c),
            }
        }
        out.push(v);
        match chars.next() {
            None => return Some(out),
            Some(',') => {}
            Some(_) => return None,
        }
    }
}

fn lite(raw: &str) -> Option<Mapped> {
    use FieldType as F;
    let up = raw.trim().to_ascii_uppercase();
    let base = up.split('(').next().unwrap_or_default().trim();
    // Declared names first, then affinity (sqlite.org/datatype3, 3.1).
    Some(match base {
        "BOOLEAN" | "BOOL" => Mapped::of(F::Bool),
        "DATETIME" | "TIMESTAMP" => Mapped::of(F::DateTime),
        "DATE" => Mapped::of(F::Date),
        "TIME" => Mapped::of(F::Time),
        "UUID" => Mapped::of(F::Uuid),
        "JSON" | "JSONB" => Mapped::of(F::Json),
        "DECIMAL" | "NUMERIC" => Mapped {
            decimal: decimal_args(&up),
            ..Mapped::of(F::Decimal)
        },
        "" | "ANY" => return None,
        b if b.contains("INT") => Mapped::of(F::I64),
        b if b.contains("CHAR") || b.contains("CLOB") || b.contains("TEXT") => Mapped {
            max_length: args(&up).and_then(|n| n.parse().ok()),
            ..Mapped::of(F::String)
        },
        b if b.contains("BLOB") => Mapped::of(F::Binary),
        b if b.contains("REAL") || b.contains("FLOA") || b.contains("DOUB") => Mapped::of(F::F64),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use FieldType as F;

    fn pg_t(name: &str, typmod: i32) -> TypeFacts {
        TypeFacts {
            name: name.into(),
            typmod,
            ..TypeFacts::default()
        }
    }

    fn ty(kind: DialectKind, raw: &str, facts: &TypeFacts) -> Option<FieldType> {
        field_type_of(kind, raw, facts).map(|m| m.ty)
    }

    #[test]
    fn pg_maps_by_typname_and_typmod() {
        let pg = DialectKind::Postgres;
        let m = field_type_of(pg, "character varying(80)", &pg_t("varchar", 84)).unwrap();
        assert_eq!((m.ty, m.max_length), (F::String, Some(80)));
        assert_eq!(
            field_type_of(pg, "text", &pg_t("text", -1))
                .unwrap()
                .max_length,
            None
        );
        // `format_type` spells this `timestamp(3) with time zone`: typname decides.
        assert_eq!(
            ty(pg, "timestamp(3) with time zone", &pg_t("timestamptz", 3)),
            Some(F::DateTime)
        );
        let naive =
            field_type_of(pg, "timestamp without time zone", &pg_t("timestamp", -1)).unwrap();
        assert_eq!(
            (naive.ty, naive.read_only),
            (F::DateTime, Some(ReadOnly::NaiveTimestamp))
        );
        let d = field_type_of(pg, "numeric(10,2)", &pg_t("numeric", 655_366)).unwrap();
        assert_eq!(d.decimal, Some(DecimalSpec::new(10, 2)));
        assert_eq!(
            field_type_of(pg, "numeric(38,2)", &pg_t("numeric", 0))
                .unwrap()
                .decimal,
            None
        );
        let arr = TypeFacts {
            dims: 1,
            ..pg_t("int8", -1)
        };
        assert_eq!(ty(pg, "bigint[]", &arr), Some(F::Array(ArrayElem::BigInt)));
        assert_eq!(
            ty(pg, "geometry(Point,4326)", &pg_t("geometry", 1)),
            Some(F::Geometry(4326))
        );
        assert_eq!(ty(pg, "vector(3)", &pg_t("vector", 3)), Some(F::Vector(3)));
    }

    #[test]
    fn pg_refuses_what_the_orm_cannot_carry() {
        let pg = DialectKind::Postgres;
        let enum_t = TypeFacts {
            user_defined: true,
            ..pg_t("mood", -1)
        };
        // A domain or enum named like a base type is still refused.
        let domain = TypeFacts {
            user_defined: true,
            ..pg_t("int4", -1)
        };
        let uuid_arr = TypeFacts {
            dims: 1,
            ..pg_t("uuid", -1)
        };
        let deep = TypeFacts {
            dims: 2,
            ..pg_t("int4", -1)
        };
        for (raw, f) in [
            ("inet", pg_t("inet", -1)),
            ("mood", enum_t),
            ("int4", domain),
            ("uuid[]", uuid_arr),
            ("integer[]", deep),
            ("geometry(Polygon,4326)", pg_t("geometry", 1)),
            ("geometry", pg_t("geometry", -1)),
        ] {
            assert_eq!(ty(pg, raw, &f), None, "{raw}");
        }
    }

    fn my_t(data_type: &str) -> TypeFacts {
        TypeFacts {
            name: data_type.into(),
            typmod: -1,
            ..TypeFacts::default()
        }
    }

    #[test]
    fn mysql_maps_by_column_type() {
        let my = DialectKind::Mysql;
        assert_eq!(ty(my, "tinyint(1)", &my_t("tinyint")), Some(F::Bool));
        assert_eq!(ty(my, "tinyint(4)", &my_t("tinyint")), Some(F::I16));
        let u = field_type_of(my, "int unsigned", &my_t("int")).unwrap();
        assert_eq!((u.ty, u.unsigned), (F::I64, true));
        assert_eq!(ty(my, "int(10) unsigned", &my_t("int")), Some(F::I64));
        assert_eq!(ty(my, "smallint unsigned", &my_t("smallint")), Some(F::I32));
        assert_eq!(ty(my, "bigint unsigned", &my_t("bigint")), Some(F::I64));
        let e = field_type_of(my, "enum('A','b','it''s')", &my_t("enum")).unwrap();
        assert_eq!(
            (e.ty, e.choices),
            (F::String, vec!["A".into(), "b".into(), "it's".into()])
        );
        let v = field_type_of(my, "varchar(36)", &my_t("varchar")).unwrap();
        assert_eq!(v.max_length, Some(36));
        assert_eq!(ty(my, "datetime(6)", &my_t("datetime")), Some(F::DateTime));
        assert_eq!(ty(my, "decimal(65,28)", &my_t("decimal")), Some(F::Decimal));
        assert_eq!(ty(my, "set('a','b')", &my_t("set")), None);
        assert_eq!(ty(my, "bit(1)", &my_t("bit")), None);
    }

    /// MariaDB: JSON is LONGTEXT with a `json_valid` check, which the catalog
    /// reads as `json`; a plain LONGTEXT stays text but takes a Json spec.
    #[test]
    fn mariadb_json_and_uuid() {
        let my = DialectKind::Mysql;
        assert_eq!(ty(my, "json", &my_t("json")), Some(F::Json));
        assert_eq!(ty(my, "longtext", &my_t("longtext")), Some(F::String));
        assert!(compatible(my, "longtext", &my_t("longtext"), F::Json));
        assert_eq!(ty(my, "uuid", &my_t("uuid")), Some(F::String));
        assert!(compatible(my, "uuid", &my_t("uuid"), F::Uuid));
        assert!(compatible(my, "char(36)", &my_t("char"), F::Uuid));
        assert!(!compatible(my, "char(32)", &my_t("char"), F::Uuid));
        assert!(!compatible(my, "varchar(255)", &my_t("varchar"), F::Json));
    }

    fn lite_ty(raw: &str) -> Option<FieldType> {
        ty(
            DialectKind::Sqlite,
            raw,
            &TypeFacts {
                name: raw.into(),
                ..TypeFacts::default()
            },
        )
    }

    #[test]
    fn sqlite_names_first_then_affinity() {
        assert_eq!(lite_ty("BOOLEAN"), Some(F::Bool));
        assert_eq!(lite_ty("datetime"), Some(F::DateTime));
        assert_eq!(lite_ty("UUID"), Some(F::Uuid));
        assert_eq!(lite_ty("DECIMAL(10,2)"), Some(F::Decimal));
        assert_eq!(lite_ty("INTEGER"), Some(F::I64));
        assert_eq!(lite_ty("BIGINT"), Some(F::I64));
        assert_eq!(lite_ty("VARCHAR(80)"), Some(F::String));
        assert_eq!(lite_ty("TEXT"), Some(F::String));
        assert_eq!(lite_ty("BLOB"), Some(F::Binary));
        assert_eq!(lite_ty("DOUBLE PRECISION"), Some(F::F64));
        for raw in ["", "ANY", "GEOGRAPHY"] {
            assert_eq!(lite_ty(raw), None, "{raw}");
        }
    }

    #[test]
    fn sqlite_text_takes_text_stored_types() {
        let lite = DialectKind::Sqlite;
        let text = TypeFacts {
            name: "TEXT".into(),
            ..TypeFacts::default()
        };
        let int = TypeFacts {
            name: "INTEGER".into(),
            ..TypeFacts::default()
        };
        for t in [F::DateTime, F::Date, F::Time, F::Uuid, F::Json, F::String] {
            assert!(compatible(lite, "TEXT", &text, t), "{t:?}");
        }
        assert!(compatible(lite, "INTEGER", &int, F::Bool));
        assert!(!compatible(lite, "TEXT", &text, F::I64));
        assert!(!compatible(
            DialectKind::Postgres,
            "text",
            &pg_t("text", -1),
            F::Uuid
        ));
    }

    /// Every portable type the DDL writes reads back as itself, or as a
    /// type its spec may name (SQLite stores dates as TEXT).
    #[test]
    fn written_types_read_back() {
        use crate::sql::Dialect as _;
        let portable = [
            F::I16,
            F::I32,
            F::I64,
            F::F32,
            F::F64,
            F::Bool,
            F::String,
            F::DateTime,
            F::Date,
            F::Time,
            F::Uuid,
            F::Json,
            F::Decimal,
            F::Binary,
        ];
        {
            let d = crate::sql::Postgres;
            for t in portable {
                let raw = d.column_type(t, None).to_ascii_lowercase();
                let name = match raw.as_str() {
                    "smallint" => "int2",
                    "integer" => "int4",
                    "bigint" => "int8",
                    "real" => "float4",
                    "double precision" => "float8",
                    "boolean" => "bool",
                    "timestamptz" => "timestamptz",
                    other => other,
                };
                assert_eq!(
                    ty(DialectKind::Postgres, &raw, &pg_t(name, -1)),
                    Some(t),
                    "{raw}"
                );
            }
        }
        {
            let d = crate::sql::MySql;
            for t in portable {
                let raw = d.column_type(t, None).to_ascii_lowercase();
                let data = raw.split('(').next().unwrap().to_owned();
                assert!(
                    compatible(DialectKind::Mysql, &raw, &my_t(&data), t),
                    "{raw} for {t:?}"
                );
            }
        }
        {
            let d = crate::sql::Sqlite;
            for t in portable {
                let raw = d.column_type(t, None);
                let f = TypeFacts {
                    name: raw.clone(),
                    ..TypeFacts::default()
                };
                assert!(
                    compatible(DialectKind::Sqlite, &raw, &f, t),
                    "{raw} for {t:?}"
                );
            }
            // F32 → REAL → F64; Decimal → NUMERIC.
            assert_eq!(lite_ty(&d.column_type(F::Decimal, None)), Some(F::Decimal));
        }
    }
}

/// The map over what each live catalog really reports.
#[cfg(test)]
mod live_tests {
    use super::*;
    use crate::migrate::v2::catalog::{read_table, LiveTable};
    use crate::sql::{raw_execute_pool, Pool};
    use crate::testkit::matrix::{drop_table, live_lock, Backend};
    use FieldType as F;

    const BACKENDS: [Backend; 3] = [Backend::Postgres, Backend::MySql, Backend::Sqlite];

    async fn table(pool: &Pool, name: &str, cols: &[String]) -> LiveTable {
        drop_table(pool, name).await;
        let sql = format!(
            "CREATE TABLE {} ({})",
            pool.dialect().quote_ident(name),
            cols.join(", ")
        );
        raw_execute_pool(&sql, Vec::new(), pool)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        read_table(pool, name).await.unwrap().unwrap()
    }

    fn mapped(pool: &Pool, t: &LiveTable, col: &str) -> Option<Mapped> {
        let c = t.columns.iter().find(|c| c.name == col).unwrap();
        c.mapped(pool.dialect().kind())
    }

    #[tokio::test]
    async fn every_written_type_reads_back() {
        let _g = live_lock().lock().await;
        let portable = [
            F::I16,
            F::I32,
            F::I64,
            F::F32,
            F::F64,
            F::Bool,
            F::String,
            F::DateTime,
            F::Date,
            F::Time,
            F::Uuid,
            F::Json,
            F::Decimal,
            F::Binary,
        ];
        for b in BACKENDS {
            let Some(pool) = b.pool().await else {
                b.skip_arm("every_written_type_reads_back");
                continue;
            };
            let d = pool.dialect();
            let kind = d.kind();
            let mut cols = vec![format!("{} BIGINT PRIMARY KEY", d.quote_ident("id"))];
            for (i, t) in portable.iter().enumerate() {
                cols.push(format!(
                    "{} {}",
                    d.quote_ident(&format!("c{i}")),
                    d.column_type(*t, None)
                ));
            }
            cols.push(format!(
                "{} {}",
                d.quote_ident("v40"),
                d.column_type(F::String, Some(40))
            ));
            let t = table(&pool, "dyn_tm", &cols).await;
            for (i, ty) in portable.iter().enumerate() {
                let c = t
                    .columns
                    .iter()
                    .find(|c| c.name == format!("c{i}"))
                    .unwrap();
                assert!(
                    compatible(kind, &c.raw_type, &c.facts, *ty),
                    "{kind:?} {ty:?} as {}",
                    c.raw_type
                );
                let read = mapped(&pool, &t, &c.name).unwrap().ty;
                let expected = match (kind, *ty) {
                    (DialectKind::Mysql, F::Uuid) => F::String,
                    (DialectKind::Sqlite, F::DateTime | F::Date | F::Time | F::Uuid | F::Json) => {
                        F::String
                    }
                    (DialectKind::Sqlite, F::I16 | F::I32 | F::Bool) => F::I64,
                    (DialectKind::Sqlite, F::F32) => F::F64,
                    (_, t) => t,
                };
                assert_eq!(read, expected, "{kind:?} {ty:?} as {}", c.raw_type);
            }
            let v = mapped(&pool, &t, "v40").unwrap();
            // SQLite's emitter writes TEXT without a length.
            let len = (kind != DialectKind::Sqlite).then_some(40);
            assert_eq!((v.ty, v.max_length), (F::String, len), "{kind:?}");
            drop_table(&pool, "dyn_tm").await;
        }
    }

    #[tokio::test]
    async fn legacy_and_odd_types_map_as_documented() {
        let _g = live_lock().lock().await;
        if let Some(pool) = Backend::Postgres.pool().await {
            let t = table(
                &pool,
                "dyn_tm_pg",
                &[
                    "id int PRIMARY KEY".into(),
                    "ts3 timestamp(3) with time zone".into(),
                    "naive timestamp".into(),
                    "j json".into(),
                    "n numeric(10,2)".into(),
                    "tags text[]".into(),
                ],
            )
            .await;
            assert_eq!(mapped(&pool, &t, "ts3").unwrap().ty, F::DateTime);
            assert_eq!(
                mapped(&pool, &t, "naive").unwrap().read_only,
                Some(ReadOnly::NaiveTimestamp)
            );
            assert_eq!(
                mapped(&pool, &t, "j").unwrap().read_only,
                Some(ReadOnly::PgJson)
            );
            assert_eq!(
                mapped(&pool, &t, "n").unwrap().decimal,
                Some(DecimalSpec::new(10, 2))
            );
            assert_eq!(
                mapped(&pool, &t, "tags").unwrap().ty,
                F::Array(ArrayElem::Text)
            );
            drop_table(&pool, "dyn_tm_pg").await;
        }
        if let Some(pool) = Backend::MySql.pool().await {
            let t = table(
                &pool,
                "dyn_tm_my",
                &[
                    "id int unsigned AUTO_INCREMENT PRIMARY KEY".into(),
                    "e enum('A','b')".into(),
                    "big bigint unsigned".into(),
                    "flag tinyint(1)".into(),
                ],
            )
            .await;
            let id = t.columns.iter().find(|c| c.name == "id").unwrap();
            assert_eq!((id.pk, id.auto), (1, true));
            let pk = mapped(&pool, &t, "id").unwrap();
            assert_eq!((pk.ty, pk.unsigned), (F::I64, true));
            assert_eq!(mapped(&pool, &t, "e").unwrap().choices, ["A", "b"]);
            assert_eq!(mapped(&pool, &t, "big").unwrap().ty, F::I64);
            assert_eq!(mapped(&pool, &t, "flag").unwrap().ty, F::Bool);
            drop_table(&pool, "dyn_tm_my").await;
        }
    }

    #[tokio::test]
    async fn unsupported_types_are_refused() {
        let _g = live_lock().lock().await;
        if let Some(pool) = Backend::Postgres.pool().await {
            for sql in [
                "DROP TABLE IF EXISTS dyn_tm_bad",
                "DROP TYPE IF EXISTS dyn_mood",
                "DROP DOMAIN IF EXISTS dyn_pos",
                "CREATE TYPE dyn_mood AS ENUM ('ok')",
                "CREATE DOMAIN dyn_pos AS int4 CHECK (VALUE > 0)",
            ] {
                raw_execute_pool(sql, Vec::new(), &pool).await.unwrap();
            }
            let t = table(
                &pool,
                "dyn_tm_bad",
                &[
                    "id int PRIMARY KEY".into(),
                    "ip inet".into(),
                    "mood dyn_mood".into(),
                    "pos dyn_pos".into(),
                    "ids uuid[]".into(),
                    "grid int[][]".into(),
                ],
            )
            .await;
            for c in ["ip", "mood", "pos", "ids", "grid"] {
                assert_eq!(mapped(&pool, &t, c), None, "pg {c}");
            }
            drop_table(&pool, "dyn_tm_bad").await;
            for sql in ["DROP TYPE dyn_mood", "DROP DOMAIN dyn_pos"] {
                raw_execute_pool(sql, Vec::new(), &pool).await.unwrap();
            }
        }
        if let Some(pool) = Backend::MySql.pool().await {
            let t = table(
                &pool,
                "dyn_tm_bad",
                &[
                    "id int PRIMARY KEY".into(),
                    "s SET('a','b')".into(),
                    "bits bit(3)".into(),
                ],
            )
            .await;
            for c in ["s", "bits"] {
                assert_eq!(mapped(&pool, &t, c), None, "mysql {c}");
            }
            drop_table(&pool, "dyn_tm_bad").await;
        }
        if let Some(pool) = Backend::Sqlite.pool().await {
            let t = table(
                &pool,
                "dyn_tm_bad",
                &[
                    "id INTEGER PRIMARY KEY".into(),
                    "g GEOGRAPHY".into(),
                    "untyped".into(),
                ],
            )
            .await;
            for c in ["g", "untyped"] {
                assert_eq!(mapped(&pool, &t, c), None, "sqlite {c}");
            }
        }
    }

    #[tokio::test]
    async fn primary_key_ordinals_come_from_the_catalog() {
        let _g = live_lock().lock().await;
        for b in BACKENDS {
            let Some(pool) = b.pool().await else {
                b.skip_arm("primary_key_ordinals_come_from_the_catalog");
                continue;
            };
            let q = |s: &str| pool.dialect().quote_ident(s);
            let t = table(
                &pool,
                "dyn_tm_pk",
                &[
                    format!("{} INTEGER NOT NULL", q("a")),
                    format!("{} INTEGER NOT NULL", q("b")),
                    format!("{} INTEGER", q("c")),
                    format!("PRIMARY KEY ({}, {})", q("b"), q("a")),
                ],
            )
            .await;
            let pk: Vec<(&str, u32)> = t.columns.iter().map(|c| (c.name.as_str(), c.pk)).collect();
            assert_eq!(pk, [("a", 2), ("b", 1), ("c", 0)], "{b:?}");
            drop_table(&pool, "dyn_tm_pk").await;
        }
        let Some(pool) = Backend::Sqlite.pool().await else {
            return;
        };
        let rowid = table(
            &pool,
            "dyn_tm_rowid",
            &["id INTEGER PRIMARY KEY".into(), "x TEXT".into()],
        )
        .await;
        assert_eq!((rowid.columns[0].pk, rowid.columns[0].auto), (1, true));
        let text = table(
            &pool,
            "dyn_tm_text",
            &["code TEXT PRIMARY KEY".into(), "x TEXT".into()],
        )
        .await;
        assert_eq!((text.columns[0].pk, text.columns[0].auto), (1, false));
    }
}
