//! Query-parameter parsing shared by list endpoints.
//!
//! [`viewset::handle_list`](crate::api::viewset) and the
//! [`ListView`](crate::templates::views::ListView) CBV read the same
//! parameters: `?page=N`, `?ordering=col`, `?search=term`, and the
//! model's own filter keys. This module holds the parts they must
//! agree on:
//!
//! * [`RESERVED_LIST_KEYS`] / [`is_reserved_list_key`] — parameters
//!   that control paging, sorting and search, so they are never
//!   filters.
//! * [`parse_ordering`] — splits `?ordering=col,-col2`.
//! * [`clamp_page_size`] — resolves `?page_size=N`.
//! * [`parse_page`] / [`page_offset`] — `?page=N` and its overflow-safe offset;
//!   [`check_offset`] refuses one past [`DEFAULT_MAX_OFFSET`] or the list's own cap.
//! * [`split_in_list`] — a `__in` value, capped at [`MAX_IN_VALUES`];
//!   [`in_values_budget`] caps all lists of a request together.
//! * [`reject_nul`] — refuses a filter, search or write-body value holding `\0`.
//!
//! Each layer still builds its own WHERE clause, because viewset
//! supports a richer filter syntax than the CBV.
//!
//! [`RESERVED_LIST_KEYS`]: crate::query::list_params::RESERVED_LIST_KEYS
//! [`is_reserved_list_key`]: crate::query::list_params::is_reserved_list_key
//! [`parse_ordering`]: crate::query::list_params::parse_ordering
//! [`clamp_page_size`]: crate::query::list_params::clamp_page_size
//! [`parse_page`]: crate::query::list_params::parse_page
//! [`page_offset`]: crate::query::list_params::page_offset
//! [`check_offset`]: crate::query::list_params::check_offset
//! [`DEFAULT_MAX_OFFSET`]: crate::query::list_params::DEFAULT_MAX_OFFSET
//! [`split_in_list`]: crate::query::list_params::split_in_list
//! [`MAX_IN_VALUES`]: crate::query::list_params::MAX_IN_VALUES
//! [`in_values_budget`]: crate::query::list_params::in_values_budget
//! [`reject_nul`]: crate::query::list_params::reject_nul

#[cfg(any(feature = "admin", feature = "tenancy", feature = "template_views"))]
use crate::core::JsonAs;
#[cfg(feature = "forms")]
use serde_json::Value;
use std::collections::HashMap;
use std::{error, fmt};

use crate::core::{ModelSchema, OrderItem};

/// The query key for the page size, unless a list renames it.
pub(crate) const PAGE_SIZE_KEY: &str = "page_size";

/// Query keys that control paging, sorting and search. A list
/// handler must never treat one of these as a model filter, even if
/// a column has the same name.
pub const RESERVED_LIST_KEYS: &[&str] = &[
    "page",
    PAGE_SIZE_KEY,
    "ordering",
    "search",
    "cursor",
    "limit",
    "offset",
];

/// `true` when `key` is one of [`RESERVED_LIST_KEYS`]. Use it to
/// skip these keys before parsing filters:
///
/// ```ignore
/// for (k, v) in &params {
///     if rustango::query::list_params::is_reserved_list_key(k) {
///         continue;
///     }
///     // ... treat as filter ...
/// }
/// ```
#[must_use]
pub fn is_reserved_list_key(key: &str) -> bool {
    RESERVED_LIST_KEYS.iter().any(|r| *r == key)
}

/// Parse `?ordering=col,-col2,col3` into [`OrderItem`]s. A leading
/// `-` means descending.
///
/// A token is dropped, without error, when it is not in `allowlist`
/// or when [`ModelSchema::field`] does not know it. An empty allowlist
/// permits nothing, so a client cannot sort by `password_hash`.
///
/// The result is empty when nothing survives, and the caller should
/// then fall back to its default ordering.
///
/// A column is kept at its first mention only, and at most
/// [`MAX_ORDERING_TERMS`] columns are kept, so a long query string
/// cannot build a huge `ORDER BY`.
#[must_use]
pub fn parse_ordering(
    raw: &str,
    allowlist: &[String],
    schema: &'static ModelSchema,
) -> Vec<OrderItem> {
    let mut seen: Vec<&'static str> = Vec::new();
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(|part| {
            let (field_name, desc) = if let Some(name) = part.strip_prefix('-') {
                (name, true)
            } else {
                (part, false)
            };
            if !allowlist.iter().any(|f| f == field_name) {
                return None;
            }
            let column = schema.field(field_name)?.column;
            // A later term on the same column cannot change the order.
            if seen.contains(&column) {
                return None;
            }
            seen.push(column);
            Some(OrderItem::column(column, desc))
        })
        .take(MAX_ORDERING_TERMS)
        .collect()
}

/// Most `?ordering=` columns [`parse_ordering`] keeps.
pub const MAX_ORDERING_TERMS: usize = 8;

/// Work out the page size from `?page_size=N`.
///
/// A value above `max` is clamped to `max`, which stops a client
/// asking for a million rows. A missing, unparseable, zero or
/// negative value gives `default`.
#[must_use]
pub fn clamp_page_size(default: i64, max: i64, params: &HashMap<String, String>) -> i64 {
    params
        .get(PAGE_SIZE_KEY)
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|n| *n > 0)
        .map_or(default, |n| n.min(max))
}

/// Most values one `?field__in=` list may carry. Far under every
/// dialect's bind limit, so a long list is a 400, not a driver error.
pub const MAX_IN_VALUES: usize = 1000;

/// Binds a list request keeps free for its other filters, search and paging.
const RESERVED_BINDS: usize = 1000;

/// A `__in` list longer than [`MAX_IN_VALUES`], or `__in` lists whose sum
/// passes [`in_values_budget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InListTooLong {
    /// One list is over [`MAX_IN_VALUES`].
    One,
    /// All lists together are over this budget.
    Total(usize),
}

impl fmt::Display for InListTooLong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::One => write!(f, "an `__in` filter takes at most {MAX_IN_VALUES} values"),
            Self::Total(n) => write!(f, "the `__in` filters take at most {n} values in total"),
        }
    }
}

/// Most `__in` values one request may carry over all its lists, so a dialect
/// with `max_bind_params` binds gets a 400 rather than a driver 500.
#[must_use]
pub fn in_values_budget(max_bind_params: usize) -> usize {
    max_bind_params.saturating_sub(RESERVED_BINDS)
}

/// Split a comma-separated `__in` value, dropping empty entries.
/// Stops reading past the cap, so a 2 MB body is not split in full.
///
/// # Errors
/// [`InListTooLong`] when more than [`MAX_IN_VALUES`] entries remain.
pub fn split_in_list(raw: &str) -> Result<Vec<&str>, InListTooLong> {
    let parts: Vec<&str> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(MAX_IN_VALUES + 1)
        .collect();
    if parts.len() > MAX_IN_VALUES {
        return Err(InListTooLong::One);
    }
    Ok(parts)
}

/// `?page=N`, 1-based. Missing, garbage, zero or negative gives page 1.
#[must_use]
pub fn parse_page(params: &HashMap<String, String>) -> i64 {
    params
        .get("page")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(1)
        .max(1)
}

/// Row offset of 1-based `page`. Saturates, so a huge page is an
/// empty page rather than a wrapped negative OFFSET.
#[must_use]
pub fn page_offset(page: i64, page_size: i64) -> i64 {
    page.max(1)
        .saturating_sub(1)
        .saturating_mul(page_size.max(0))
}

/// The 1-based last page of `total` rows; an empty list has one page.
#[cfg(any(feature = "admin", feature = "tenancy", feature = "template_views"))]
pub(crate) fn last_page(total: i64, page_size: i64) -> i64 {
    (total - 1).max(0) / page_size.max(1) + 1
}

/// The total of a list whose page at `offset` holds `rows` of at most
/// `limit`: a page that is not full is the last one. `None` when only a
/// count can tell: a full page, or an empty one past the end.
#[cfg(any(feature = "admin", feature = "tenancy", feature = "template_views"))]
pub(crate) fn total_of_last_page(offset: i64, limit: i64, rows: usize) -> Option<i64> {
    let rows = i64::try_from(rows).ok()?;
    (rows < limit && (rows > 0 || offset == 0)).then(|| offset.saturating_add(rows))
}

/// Rows a ViewSet or template list's "view" hook scan reads by default: a
/// fifth of the admin's default.
#[cfg(any(feature = "admin", feature = "tenancy", feature = "template_views"))]
pub(crate) const DEFAULT_VIEW_HOOK_SCAN_CAP: usize = 2_000;

/// The largest `view_hook_scan_cap`: each list request reads that many rows.
#[cfg(any(feature = "admin", feature = "tenancy", feature = "template_views"))]
pub(crate) const MAX_VIEW_HOOK_SCAN_CAP: usize = 100_000;

/// Default deepest row a list may skip to: a deeper `OFFSET` reads every
/// skipped row, so one short URL costs a near-full scan.
pub const DEFAULT_MAX_OFFSET: usize = 10_000;

/// An offset past the list's cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct OffsetTooDeep;

impl fmt::Display for OffsetTooDeep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("this page is too deep; narrow the list with filters or use cursor pagination")
    }
}

impl error::Error for OffsetTooDeep {}

/// `offset`, unless it is past `max`; `max = 0` lifts the cap.
///
/// # Errors
/// [`OffsetTooDeep`] when `offset > max`.
pub fn check_offset(offset: i64, max: usize) -> Result<i64, OffsetTooDeep> {
    let cap = i64::try_from(max).unwrap_or(i64::MAX);
    if max > 0 && offset > cap {
        Err(OffsetTooDeep)
    } else {
        Ok(offset)
    }
}

/// A filter, search or write-body value holding a NUL byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct NulInValue;

impl fmt::Display for NulInValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a value must not contain a NUL byte")
    }
}

impl error::Error for NulInValue {}

/// `value`, unless it holds `\0`. Postgres refuses NUL in text, so every
/// backend answers 400 for it rather than PG alone failing with a 500.
///
/// # Errors
/// [`NulInValue`] when `value` contains a NUL byte.
pub fn reject_nul(value: &str) -> Result<&str, NulInValue> {
    if value.contains('\0') {
        Err(NulInValue)
    } else {
        Ok(value)
    }
}

/// [`reject_nul`] on every value of a decoded form body.
// `tenancy` implies `admin`; a `forms`-only build has no form extractor.
#[cfg(any(feature = "admin", feature = "template_views"))]
pub(crate) fn reject_nul_in<V: AsRef<str>>(
    values: impl IntoIterator<Item = V>,
) -> Result<(), NulInValue> {
    values
        .into_iter()
        .try_for_each(|v| reject_nul(v.as_ref()).map(drop))
}

/// [`reject_nul`] on urlencoded bytes, keys included. Decoding makes a NUL
/// only of a raw one or of `%00`.
#[cfg(any(feature = "admin", feature = "template_views"))]
pub(crate) fn reject_nul_urlencoded(bytes: &[u8]) -> Result<(), NulInValue> {
    if bytes.contains(&0) || bytes.windows(3).any(|w| w == b"%00") {
        return Err(NulInValue);
    }
    Ok(())
}

/// [`reject_nul`] on every key and string of a JSON body, nested ones too.
#[cfg(feature = "forms")]
pub(crate) fn reject_nul_json(value: &Value) -> Result<(), NulInValue> {
    match value {
        Value::String(s) => reject_nul(s).map(drop),
        Value::Array(items) => items.iter().try_for_each(reject_nul_json),
        Value::Object(map) => map.iter().try_for_each(|(k, v)| {
            reject_nul(k)?;
            reject_nul_json(v)
        }),
        Value::Null | Value::Bool(_) | Value::Number(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{FieldSchema, FieldType};

    /// An empty allow-list sorts on nothing, not on every column.
    #[test]
    fn parse_ordering_with_an_empty_allowlist_is_empty() {
        static FIELDS: &[FieldSchema] = &[FieldSchema::new("secret", "secret", FieldType::String)];
        let mut schema = ModelSchema::new("lp_t", "lp_t");
        schema.fields = FIELDS;
        let schema: &'static ModelSchema = Box::leak(Box::new(schema));
        assert!(parse_ordering("secret,-secret", &[], schema).is_empty());
        let allowed = parse_ordering("-secret", &["secret".to_owned()], schema);
        assert_eq!(allowed.len(), 1);
    }

    /// Repeats collapse to the first mention, and at most eight columns sort.
    #[test]
    fn parse_ordering_dedups_and_caps() {
        static FIELDS: &[FieldSchema] = &[
            FieldSchema::new("a", "a", FieldType::String),
            FieldSchema::new("b", "b", FieldType::String),
        ];
        let mut schema = ModelSchema::new("lp_d", "lp_d");
        schema.fields = FIELDS;
        let schema: &'static ModelSchema = Box::leak(Box::new(schema));
        let allow = ["a".to_owned(), "b".to_owned()];
        let raw = ["-a"; 10_000].join(",") + ",b";
        let got = parse_ordering(&raw, &allow, schema);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], OrderItem::column("a", true));
        assert_eq!(got[1], OrderItem::column("b", false));
        // A space after the comma is no part of the name.
        assert_eq!(parse_ordering("-a, b ", &allow, schema), got);

        let many: Vec<String> = (0..12).map(|i| format!("f{i}")).collect();
        let fields: &'static [FieldSchema] = Box::leak(
            many.iter()
                .map(|n| {
                    let n: &'static str = Box::leak(n.clone().into_boxed_str());
                    FieldSchema::new(n, n, FieldType::String)
                })
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let mut wide = ModelSchema::new("lp_w", "lp_w");
        wide.fields = fields;
        let wide: &'static ModelSchema = Box::leak(Box::new(wide));
        let got = parse_ordering(&many.join(","), &many, wide);
        assert_eq!(got.len(), MAX_ORDERING_TERMS);
    }

    #[test]
    fn page_offset_saturates_instead_of_wrapping() {
        assert_eq!(page_offset(1, 20), 0);
        assert_eq!(page_offset(3, 20), 40);
        assert_eq!(page_offset(i64::MAX, 50), i64::MAX);
        assert_eq!(page_offset(i64::MIN, 50), 0);
    }

    #[cfg(any(feature = "admin", feature = "tenancy", feature = "template_views"))]
    #[test]
    fn only_a_last_page_shows_the_total() {
        assert_eq!(total_of_last_page(0, 20, 3), Some(3));
        assert_eq!(total_of_last_page(0, 20, 0), Some(0));
        assert_eq!(total_of_last_page(40, 20, 19), Some(59));
        assert_eq!(total_of_last_page(0, 20, 20), None, "a full page");
        assert_eq!(total_of_last_page(40, 20, 0), None, "past the end");
    }

    #[test]
    fn check_offset_refuses_past_the_cap_and_zero_lifts_it() {
        assert_eq!(check_offset(10, 10), Ok(10));
        assert_eq!(check_offset(11, 10), Err(OffsetTooDeep));
        assert_eq!(check_offset(i64::MAX, 0), Ok(i64::MAX));
    }

    #[test]
    fn parse_page_clamps_to_one() {
        let mut p = HashMap::new();
        assert_eq!(parse_page(&p), 1);
        p.insert("page".into(), "-4".into());
        assert_eq!(parse_page(&p), 1);
        p.insert("page".into(), i64::MAX.to_string());
        assert_eq!(parse_page(&p), i64::MAX);
    }

    #[test]
    fn in_list_cap_is_under_every_dialect_bind_limit() {
        use crate::sql::Dialect as _;
        assert!(MAX_IN_VALUES < crate::sql::Postgres.max_bind_params());
        assert!(MAX_IN_VALUES < crate::sql::MySql.max_bind_params());
        assert!(MAX_IN_VALUES < crate::sql::Sqlite.max_bind_params());
    }

    #[test]
    fn split_in_list_caps_values() {
        let ok = vec!["1"; MAX_IN_VALUES].join(",");
        assert_eq!(split_in_list(&ok).unwrap().len(), MAX_IN_VALUES);
        let long = vec!["1"; MAX_IN_VALUES + 1].join(",");
        assert_eq!(split_in_list(&long), Err(InListTooLong::One));
        assert_eq!(split_in_list("1,,2, ").unwrap(), ["1", "2"]);
    }

    #[test]
    fn reserved_keys_match_documented_set() {
        for k in [
            "page",
            "page_size",
            "ordering",
            "search",
            "cursor",
            "limit",
            "offset",
        ] {
            assert!(is_reserved_list_key(k), "{k} should be reserved");
        }
        assert!(!is_reserved_list_key("name"));
        assert!(!is_reserved_list_key("created_at"));
        assert!(!is_reserved_list_key(""));
    }

    #[test]
    fn clamp_page_size_picks_param_when_valid() {
        let mut p = HashMap::new();
        p.insert("page_size".into(), "30".into());
        assert_eq!(clamp_page_size(20, 100, &p), 30);
    }

    #[test]
    fn clamp_page_size_caps_at_max() {
        let mut p = HashMap::new();
        p.insert("page_size".into(), "999".into());
        assert_eq!(clamp_page_size(20, 100, &p), 100);
    }

    #[test]
    fn clamp_page_size_falls_back_on_missing() {
        let p = HashMap::new();
        assert_eq!(clamp_page_size(20, 100, &p), 20);
    }

    #[test]
    fn clamp_page_size_falls_back_on_garbage() {
        let mut p = HashMap::new();
        p.insert("page_size".into(), "not-a-number".into());
        assert_eq!(clamp_page_size(20, 100, &p), 20);
    }

    #[test]
    fn clamp_page_size_falls_back_on_zero_or_negative() {
        let mut p = HashMap::new();
        p.insert("page_size".into(), "0".into());
        assert_eq!(clamp_page_size(20, 100, &p), 20);
        p.insert("page_size".into(), "-5".into());
        assert_eq!(clamp_page_size(20, 100, &p), 20);
    }
}

/// A query-string bool: `true`/`1`/`yes` or `false`/`0`/`no`, any case.
#[must_use]
#[cfg(any(feature = "admin", feature = "tenancy", feature = "template_views"))]
pub(crate) fn parse_bool_param(raw: &str) -> Option<bool> {
    match raw.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

/// Why a `filter_json_paths` entry cannot be declared: the first segment
/// is not a JSON field, a key is unsafe or looks like a lookup, or the
/// type is not one a query string can hold.
#[cfg(any(feature = "admin", feature = "tenancy", feature = "template_views"))]
pub(crate) fn check_json_filter_path(
    schema: &'static ModelSchema,
    path: &str,
    as_: JsonAs,
) -> Result<(), String> {
    use crate::core::FieldType;
    if !matches!(as_, JsonAs::String | JsonAs::Number | JsonAs::Bool) {
        return Err(format!("`{path}`: declare JsonAs::String, Number or Bool"));
    }
    let Some((name, keys)) = path.split_once("__") else {
        return Err(format!("`{path}`: expected `<json field>__<key>`"));
    };
    if schema.field(name).is_none_or(|f| f.ty != FieldType::Json) {
        return Err(format!(
            "`{path}`: `{}` has no JSON field `{name}`",
            schema.name
        ));
    }
    if keys
        .split("__")
        .any(|k| !crate::core::is_safe_json_key(k) || super::is_lookup_suffix(k))
    {
        return Err(format!(
            "`{path}`: a key is outside [A-Za-z0-9_] or looks like a lookup"
        ));
    }
    Ok(())
}

/// The predicate for a query key on a declared JSON path: the path itself
/// (`exact`) or, with `lookups`, the path plus one `__lookup`. The text is
/// parsed to the declared type. `None` when no declared path matches.
#[cfg(any(feature = "admin", feature = "tenancy", feature = "template_views"))]
pub(crate) fn json_path_filter(
    schema: &'static ModelSchema,
    paths: &[(String, JsonAs)],
    key: &str,
    raw: &str,
    lookups: bool,
) -> Option<Result<Option<crate::core::WhereExpr>, String>> {
    use crate::core::SqlValue;
    let (path, as_, lookup) = paths.iter().find_map(|(p, as_)| {
        let rest = key.strip_prefix(p.as_str())?;
        match rest.strip_prefix("__") {
            None if rest.is_empty() => Some((p, *as_, "exact")),
            // One lookup, never a deeper key: the full path is the allow list.
            Some(lk) if lookups && !lk.contains("__") && super::is_lookup_suffix(lk) => {
                Some((p, *as_, lk))
            }
            _ => None,
        }
    })?;
    if raw.is_empty() {
        return Some(Ok(None));
    }
    let bad = |what: &str| -> Result<SqlValue, String> { Err(format!("filter `{key}`: {what}")) };
    let one = |s: &str| -> Result<SqlValue, String> {
        match as_ {
            JsonAs::Number => s
                .parse::<i64>()
                .map(SqlValue::I64)
                .or_else(|_| s.parse::<rust_decimal::Decimal>().map(SqlValue::Decimal))
                .or_else(|_| bad("expects a number")),
            JsonAs::Bool => parse_bool_param(s)
                .map(SqlValue::Bool)
                .ok_or_else(|| format!("filter `{key}`: expects `true` or `false`")),
            _ => Ok(SqlValue::String(s.to_owned())),
        }
    };
    let value = match lookup {
        "in" | "not_in" => split_in_list(raw)
            .map_err(|e| e.to_string())
            .and_then(|parts| parts.into_iter().map(one).collect::<Result<Vec<_>, _>>())
            .map(SqlValue::List),
        "isnull" => parse_bool_param(raw)
            .map(SqlValue::Bool)
            .ok_or_else(|| format!("filter `{key}`: expects `true` or `false`")),
        _ => one(raw),
    };
    let (name, keys) = path.split_once("__").unwrap_or((path, ""));
    let Some(field) = schema.field(name) else {
        return Some(Err(format!("filter `{key}`: unknown field")));
    };
    let rest = if lookup == "exact" {
        keys.to_owned()
    } else {
        format!("{keys}__{lookup}")
    };
    Some(value.and_then(|v| {
        super::json_key_where(crate::core::Expr::Column(field.column), name, &rest, v)
            .map(Some)
            .map_err(|e| format!("filter `{key}`: {e}"))
    }))
}
