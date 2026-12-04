//! Fixture JSON to SQL values, and the serial reset after rows are loaded
//! with explicit ids. Used by `loaddata`, the v2 engine and `orm::fixtures`.

/// The serial-counter reset for `schema`, with its binds; `None` when
/// the PK is not an auto integer or the dialect needs none.
pub(crate) fn reset_sequence_stmt(
    dialect: &dyn crate::sql::Dialect,
    schema: &crate::core::ModelSchema,
) -> Option<(String, Vec<crate::core::SqlValue>)> {
    use crate::core::FieldType as T;
    let pk = schema.primary_key()?;
    if !pk.auto || !matches!(pk.ty, T::I16 | T::I32 | T::I64) {
        return None;
    }
    let sql = dialect.reset_sequence_sql(schema.table, pk.column)?;
    let binds = vec![
        crate::core::SqlValue::String(dialect.quote_ident(schema.table)),
        crate::core::SqlValue::String(pk.column.to_owned()),
    ];
    Some((sql, binds))
}

/// Map a JSON value onto an [`crate::core::SqlValue`] using the target
/// field's declared [`crate::core::FieldType`].
///
/// String inputs are reparsed for typed fields:
/// - Decimal: `rust_decimal::Decimal::from_str`
/// - Date: `chrono::NaiveDate::parse_from_str("%Y-%m-%d")`
/// - DateTime: RFC 3339 / `%Y-%m-%dT%H:%M:%S`
/// - Time: `%H:%M:%S%.f` then `%H:%M`
/// - Uuid: `Uuid::parse_str`
/// - Binary: lowercase hex
///
/// Object / Array JSON nodes always land as `SqlValue::Json`.
pub(crate) fn json_to_sql_value(
    v: &serde_json::Value,
    field: &crate::core::FieldSchema,
) -> Result<crate::core::SqlValue, String> {
    json_to_sql_value_of(v, field.ty)
}

/// [`json_to_sql_value`] for a bare column type.
pub(crate) fn json_to_sql_value_of(
    v: &serde_json::Value,
    ty: crate::core::FieldType,
) -> Result<crate::core::SqlValue, String> {
    use crate::core::{FieldType, SqlValue};
    if v.is_null() {
        return Ok(SqlValue::Null);
    }
    match ty {
        FieldType::I16 => v
            .as_i64()
            .and_then(|n| i16::try_from(n).ok())
            .map(SqlValue::I16)
            .ok_or_else(|| format!("expected i16, got {v}")),
        FieldType::I32 => v
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .map(SqlValue::I32)
            .ok_or_else(|| format!("expected i32, got {v}")),
        // Integer-shaped strings too (e.g. SQLite NUMERIC).
        FieldType::I64 => v
            .as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
            .map(SqlValue::I64)
            .ok_or_else(|| format!("expected i64, got {v}")),
        FieldType::F32 => v
            .as_f64()
            .map(|n| SqlValue::F32(n as f32))
            .ok_or_else(|| format!("expected f32, got {v}")),
        FieldType::F64 => v
            .as_f64()
            .map(SqlValue::F64)
            .ok_or_else(|| format!("expected f64, got {v}")),
        FieldType::Bool => v
            .as_bool()
            .map(SqlValue::Bool)
            .ok_or_else(|| format!("expected bool, got {v}")),
        FieldType::String => v
            .as_str()
            .map(|s| SqlValue::String(s.to_owned()))
            .ok_or_else(|| format!("expected string, got {v}")),
        FieldType::DateTime => {
            let s = v
                .as_str()
                .ok_or_else(|| format!("expected string for DateTime, got {v}"))?;
            chrono::DateTime::parse_from_rfc3339(s)
                .map(|d| SqlValue::DateTime(d.with_timezone(&chrono::Utc)))
                .or_else(|_| {
                    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S")
                        .map(|ndt| SqlValue::DateTime(ndt.and_utc()))
                })
                .map_err(|e| format!("DateTime parse: {e}"))
        }
        FieldType::Date => {
            let s = v
                .as_str()
                .ok_or_else(|| format!("expected string for Date, got {v}"))?;
            chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .map(SqlValue::Date)
                .map_err(|e| format!("Date parse: {e}"))
        }
        FieldType::Time => {
            let s = v
                .as_str()
                .ok_or_else(|| format!("expected string for Time, got {v}"))?;
            // `%.f` too: dumpdata writes `12:34:56.789` (#1911).
            chrono::NaiveTime::parse_from_str(s, "%H:%M:%S%.f")
                .or_else(|_| chrono::NaiveTime::parse_from_str(s, "%H:%M"))
                .map(SqlValue::Time)
                .map_err(|e| format!("Time parse: {e}"))
        }
        FieldType::Uuid => {
            let s = v
                .as_str()
                .ok_or_else(|| format!("expected string for Uuid, got {v}"))?;
            uuid::Uuid::parse_str(s)
                .map(SqlValue::Uuid)
                .map_err(|e| format!("Uuid parse: {e}"))
        }
        FieldType::Json => Ok(SqlValue::Json(v.clone())),
        FieldType::Decimal => {
            let s = v
                .as_str()
                .map(str::to_owned)
                .or_else(|| v.as_f64().map(|n| n.to_string()))
                .or_else(|| v.as_i64().map(|n| n.to_string()))
                .ok_or_else(|| format!("expected number/string for Decimal, got {v}"))?;
            s.parse::<rust_decimal::Decimal>()
                .map(SqlValue::Decimal)
                .map_err(|e| format!("Decimal parse: {e}"))
        }
        FieldType::Binary => {
            let s = v
                .as_str()
                .ok_or_else(|| format!("expected lowercase-hex string for Binary, got {v}"))?;
            if s.len() % 2 != 0 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("Binary: not a valid lowercase-hex string".into());
            }
            let bytes: Vec<u8> = s
                .as_bytes()
                .chunks_exact(2)
                .map(|c| {
                    let h = (c[0] as char).to_digit(16).unwrap_or(0) as u8;
                    let l = (c[1] as char).to_digit(16).unwrap_or(0) as u8;
                    (h << 4) | l
                })
                .collect();
            Ok(SqlValue::Binary(bytes))
        }
        // #341 — PG array column from a fixture JSON array.
        FieldType::Array(elem) => {
            let arr = v
                .as_array()
                .ok_or_else(|| format!("expected JSON array for Array column, got {v}"))?;
            let items = arr
                .iter()
                .map(|el| match elem {
                    crate::core::ArrayElem::Text => el
                        .as_str()
                        .map(|s| SqlValue::String(s.to_owned()))
                        .ok_or_else(|| format!("expected string array element, got {el}")),
                    crate::core::ArrayElem::Int => el
                        .as_i64()
                        .and_then(|n| i32::try_from(n).ok())
                        .map(SqlValue::I32)
                        .ok_or_else(|| format!("expected i32 array element, got {el}")),
                    crate::core::ArrayElem::BigInt => el
                        .as_i64()
                        .map(SqlValue::I64)
                        .ok_or_else(|| format!("expected i64 array element, got {el}")),
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(SqlValue::Array(items))
        }
        // #343 — PG range column from a fixture: a range-literal string
        // (`"[1,10)"`), bound as-is and implicit-cast by PG.
        FieldType::Range(_) => v
            .as_str()
            .map(|s| SqlValue::RangeLiteral(s.to_owned()))
            .ok_or_else(|| format!("expected range-literal string for Range column, got {v}")),
        // #342 — PG hstore column from a fixture: a JSON object whose
        // values are strings or null.
        FieldType::HStore => {
            let obj = v
                .as_object()
                .ok_or_else(|| format!("expected JSON object for HStore column, got {v}"))?;
            let pairs = obj
                .iter()
                .map(|(k, val)| match val {
                    serde_json::Value::String(s) => Ok((k.clone(), Some(s.clone()))),
                    serde_json::Value::Null => Ok((k.clone(), None)),
                    other => Err(format!("hstore value must be string or null, got {other}")),
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(SqlValue::HStore(pairs))
        }
        // #824 — pgvector column from a fixture: a JSON array of numbers.
        FieldType::Vector(_) => {
            let arr = v
                .as_array()
                .ok_or_else(|| format!("expected JSON array for Vector column, got {v}"))?;
            let items = arr
                .iter()
                .map(|el| {
                    el.as_f64()
                        .map(|n| n as f32)
                        .ok_or_else(|| format!("expected numeric vector element, got {el}"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(SqlValue::Vector(items))
        }
        // #443 — PostGIS geometry from a fixture: a JSON Point object
        // (`{"x": .., "y": .., "srid": ..}`; `srid` defaults to 4326).
        FieldType::Geometry(_) => {
            let p: crate::sql::Point = serde_json::from_value(v.clone())
                .map_err(|e| format!("expected JSON {{x, y, srid?}} for geometry column: {e}"))?;
            Ok(p.into())
        }
    }
}
