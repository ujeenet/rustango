//! Ad-hoc joins.
//!
//! [`crate::query::QuerySet::select_related`] follows FK edges for you.
//! This module is the escape hatch: join any table on any predicate.
//! The predicate is a plain [`WhereExpr`], the same type `WHERE` uses,
//! so `and()` / `or()` / `Not` / function calls all work in the `ON`
//! clause.
//!
//! [`WhereExpr`]: crate::core::WhereExpr
//!
//! ```ignore
//! use rustango::core::joins::aliased;
//! use rustango::core::{JoinKind, Op, WhereExpr};
//!
//! // INNER JOIN comment AS c ON c.post_id = post.id AND c.is_approved = true
//! let on = WhereExpr::And(vec![
//!     WhereExpr::ExprCompare {
//!         lhs: aliased("c", "post_id"),
//!         op: Op::Eq,
//!         rhs: aliased("post", "id"),
//!     },
//!     WhereExpr::Predicate(rustango::core::Filter::new(
//!         "is_approved",
//!         Op::Eq,
//!         rustango::core::SqlValue::Bool(true),
//!     )),
//! ]);
//! Post::objects()
//!     .join(Comment::SCHEMA, "c", JoinKind::Inner, on)
//!     .fetch(&pool).await?;
//! ```
//!
//! ## Naming columns inside `on`
//!
//! - Bare `Filter` / `ColumnFilter` columns belong to the joined
//!   alias, the one you passed to `.join(...)`.
//! - `aliased(alias, col)` emits `"<alias>"."<col>"`. Use it to point
//!   back at the outer table or at an earlier join. The outer alias is
//!   the outer model's `table` name.
//! - `WhereExpr::ExprCompare` takes an alias on both sides. Use it for
//!   the column-on-column join condition.
//!
//! ## When to reach for ad-hoc joins
//!
//! | Need | Tool |
//! |---|---|
//! | Pull related rows along with the main row | `select_related` |
//! | Filter the main rows by a related-table predicate | `exists(...)` / `not_exists(...)` |
//! | Need both joined columns AND a custom join predicate | `join(...)` |
//! | One-shot anti-join | `not_exists(...)` |
//!
//! ## Dialect support
//!
//! `Inner` and `Left` work everywhere. `Right` is PG and MySQL only.
//! `Full` is PG only. The others raise
//! [`SqlError::JoinKindNotSupported`].
//!
//! [`SqlError::JoinKindNotSupported`]: crate::sql::SqlError::JoinKindNotSupported

use super::expr::Expr;
use super::query::{Op, WhereExpr};
use super::SqlValue;
use std::fmt;

/// Shorthand for [`Expr::AliasedColumn`]. The alias is either a join's
/// alias (the second argument to `.join(...)`) or the outer model's
/// `table` name.
#[must_use]
pub fn aliased(alias: &'static str, column: &'static str) -> Expr {
    Expr::AliasedColumn { alias, column }
}

/// Ends the alias of a relation named like its model's own table, which the
/// FROM already uses. No field name holds a `$`, so no other alias ends so.
const RENAMED: &str = "$rel";

/// The alias relation `path` of a model on `table` joins under, when `path`
/// itself is taken. SQLite, and MySQL on some systems, ignore an alias's case.
pub(crate) fn renamed_alias(table: &str, path: &str) -> Option<String> {
    path.eq_ignore_ascii_case(table)
        .then(|| format!("{path}{RENAMED}"))
}

/// The relation path a join `alias` stands for: what its result labels and
/// `select_related` use.
pub(crate) fn relation_path(alias: &str) -> &str {
    alias.strip_suffix(RENAMED).unwrap_or(alias)
}

/// Longest result label PostgreSQL keeps; [`sql_label`] cuts longer ones.
const MAX_LABEL: usize = 63;

/// A joined column's result label, held inline: row decoding looks one up
/// per joined column per row, so it must not allocate.
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct JoinedLabel {
    buf: [u8; MAX_LABEL],
    len: usize,
}

impl JoinedLabel {
    const EMPTY: Self = Self {
        buf: [0; MAX_LABEL],
        len: 0,
    };

    /// Append `part`; the caller keeps the total within [`MAX_LABEL`].
    fn push(&mut self, part: &str) {
        let end = self.len + part.len();
        self.buf[self.len..end].copy_from_slice(part.as_bytes());
        self.len = end;
    }

    /// The label text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        // Only whole `&str`s are pushed, so the bytes are UTF-8.
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or_default()
    }
}

impl std::ops::Deref for JoinedLabel {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for JoinedLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for JoinedLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl PartialEq<&str> for JoinedLabel {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

/// The SQL result-column name of joined column `alias.column`. Only a
/// label past [`MAX_LABEL`] bytes, which is cut and hashed, allocates.
#[doc(hidden)]
#[must_use]
pub fn joined_label(alias: &str, column: &str) -> JoinedLabel {
    let alias = relation_path(alias);
    let mut label = JoinedLabel::EMPTY;
    if alias.len() + 2 + column.len() <= MAX_LABEL {
        label.push(alias);
        label.push("__");
        label.push(column);
    } else {
        label.push(&sql_label(&joined_key(alias, column)));
    }
    label
}

/// `name` as a result label: past 63 bytes it is cut and hashed, as PG
/// would truncate it and a read by the full name would miss.
pub(crate) fn sql_label(name: &str) -> std::borrow::Cow<'_, str> {
    const MAX: usize = MAX_LABEL;
    if name.len() <= MAX {
        return name.into();
    }
    // FNV-1a: stable across builds, so writer and reader agree.
    let hash = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    let mut head = MAX - 17;
    while !name.is_char_boundary(head) {
        head -= 1;
    }
    format!("{}_{hash:016x}", &name[..head]).into()
}

/// The `alias__column` key a joined column is reported under.
pub(crate) fn joined_key(alias: &str, column: &str) -> String {
    let mut out = String::with_capacity(alias.len() + 2 + column.len());
    push_joined_key(&mut out, alias, column);
    out
}

/// [`joined_key`] appended to `out`.
pub(crate) fn push_joined_key(out: &mut String, alias: &str, column: &str) {
    out.push_str(relation_path(alias));
    out.push_str("__");
    out.push_str(column);
}

/// Predicate builder for JOIN `on` clauses. Emits
/// `"<alias>"."<col>" <op> <value>`. Use it whenever the column you
/// filter on does not belong to the join's own alias.
///
/// # Why prefer this over a bare typed filter
///
/// Inside `on`, bare `Filter` columns are qualified with the joined
/// alias. So `Post::status.eq("draft").into()`, where `Post` is the
/// *outer* model, emits `"<joined_alias>"."status"`. The
/// `TypedFilter<Post>` loses its model tag at the `Into<WhereExpr>`
/// boundary, so the compiler cannot catch this.
///
/// `col_filter` sets the alias itself through
/// [`Expr::AliasedColumn`] + [`WhereExpr::ExprCompare`], so the SQL
/// matches the call site:
///
/// ```ignore
/// use rustango::core::joins::col_filter;
/// use rustango::core::Op;
///
/// // ON c.post_id = post.id AND post.status = 'draft'
/// let on = WhereExpr::And(vec![
///     WhereExpr::ExprCompare {
///         lhs: aliased("c", "post_id"),
///         op: Op::Eq,
///         rhs: aliased("post", "id"),
///     },
///     // Safe: explicitly qualifies to the outer table.
///     col_filter("post", "status", Op::Eq, "draft"),
/// ]);
/// ```
///
/// Only the comparison ops (`Eq`, `Ne`, `Lt`, `Lte`, `Gt`, `Gte`) make
/// sense here. Anything else fails with
/// [`SqlError::OpNotSupportedInDialect`] when the SQL is written. For
/// `IN` / `BETWEEN` / `IS NULL` on an aliased column, build the
/// `WhereExpr` by hand.
///
/// [`SqlError::OpNotSupportedInDialect`]: crate::sql::SqlError::OpNotSupportedInDialect
#[must_use]
pub fn col_filter(
    alias: &'static str,
    column: &'static str,
    op: Op,
    value: impl Into<SqlValue>,
) -> WhereExpr {
    WhereExpr::ExprCompare {
        lhs: Expr::AliasedColumn { alias, column },
        op,
        rhs: Expr::Literal(value.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliased_emits_aliased_column_variant() {
        let e = aliased("comments", "post_id");
        assert_eq!(
            e,
            Expr::AliasedColumn {
                alias: "comments",
                column: "post_id",
            },
        );
    }

    #[test]
    fn long_joined_labels_fit_and_stay_distinct() {
        assert_eq!(joined_label("author", "name"), "author__name");
        let alias = "a".repeat(60);
        let (x, y) = (
            joined_label(&alias, "first"),
            joined_label(&alias, "second"),
        );
        assert!(x.len() <= 63 && y.len() <= 63, "{x} {y}");
        assert_ne!(x, y);
        assert_eq!(x, joined_label(&alias, "first"));
    }

    /// The inline label is the one the SELECT writer emits, at every length.
    #[test]
    fn joined_label_matches_the_written_label() {
        for (alias, column) in [
            ("author", "name"),
            (&*"a".repeat(55), "abcdef"),  // 63 bytes: kept whole
            (&*"a".repeat(55), "abcdefg"), // 64 bytes: cut and hashed
            (&*"é".repeat(30), "colonne"),
        ] {
            let label = joined_label(alias, column);
            assert_eq!(label.as_str(), sql_label(&joined_key(alias, column)));
        }
    }

    /// `Copy` rules out a heap buffer: decoding a joined column allocates nothing.
    #[test]
    fn joined_label_is_inline() {
        fn copy<T: Copy>(_: T) {}
        copy(joined_label("author", "name"));
    }

    #[test]
    fn col_filter_wraps_into_expr_compare_with_aliased_lhs() {
        let w = col_filter("post", "status", Op::Eq, "draft");
        match w {
            WhereExpr::ExprCompare {
                lhs: Expr::AliasedColumn { alias, column },
                op,
                rhs: Expr::Literal(SqlValue::String(s)),
            } => {
                assert_eq!(alias, "post");
                assert_eq!(column, "status");
                assert_eq!(op, Op::Eq);
                assert_eq!(s, "draft");
            }
            _ => panic!("expected ExprCompare with aliased LHS + literal RHS, got {w:?}"),
        }
    }
}
