//! What the pages say, in plain words: kinds, defaults, rules, steps, errors.

use axum::http::StatusCode;
use rustango::sql::RetryError as _;

use crate::{
    DynColumn, DynCondition, DynDefault, DynExpr, DynFunction, DynModelError, DynOnDelete, DynOp,
    DynStep, DynType, DynValue,
};

/// A column's kind.
pub(super) fn kind_of(c: &DynColumn) -> String {
    if c.references.is_some() {
        return "Link".to_owned();
    }
    match (c.ty, c.max_length, c.decimal) {
        (DynType::String, Some(n), _) => format!("Text, up to {n}"),
        (DynType::String, None, _) => "Long text".to_owned(),
        (DynType::Decimal, _, Some(d)) => format!("Decimal, {},{}", d.digits, d.places),
        (ty, ..) => match ty {
            DynType::I16 | DynType::I32 | DynType::I64 => "Whole number",
            DynType::F32 | DynType::F64 | DynType::Decimal => "Decimal number",
            DynType::Bool => "Yes or no",
            DynType::Date => "Date",
            DynType::DateTime => "Date and time",
            DynType::Time => "Time",
            DynType::Uuid => "UUID",
            DynType::Json => "JSON",
            DynType::Binary => "File data",
            DynType::String => "Text",
        }
        .to_owned(),
    }
}

/// `v` as a form takes it back.
pub(super) fn value_text(v: &DynValue) -> String {
    match v {
        DynValue::Bool(true) => "yes".to_owned(),
        DynValue::Bool(false) => "no".to_owned(),
        DynValue::Int(n) => n.to_string(),
        DynValue::Float(n) => n.to_string(),
        DynValue::Text(s) => s.clone(),
        DynValue::Decimal(d) => d.to_string(),
        DynValue::DateTime(t) => t.format("%Y-%m-%dT%H:%M:%S").to_string(),
        DynValue::Date(d) => d.to_string(),
        DynValue::Time(t) => t.to_string(),
        DynValue::Uuid(u) => u.to_string(),
    }
}

/// The default as a form takes it back; empty for none.
pub(super) fn default_text(c: &DynColumn) -> String {
    match &c.default {
        None => String::new(),
        Some(DynDefault::Now) => "now".to_owned(),
        Some(DynDefault::Value(v)) => value_text(v),
    }
}

/// What happens to a row when the row it links to is deleted.
pub(super) const fn on_delete_text(rule: DynOnDelete) -> &'static str {
    match rule {
        DynOnDelete::Restrict => "A row in use cannot be deleted",
        DynOnDelete::Cascade => "Deleted together",
        DynOnDelete::SetNull => "Left empty when the other row is deleted",
    }
}

fn op_text(op: DynOp) -> &'static str {
    match op {
        DynOp::Eq => "is",
        DynOp::Ne => "is not",
        DynOp::Lt => "is less than",
        DynOp::Lte => "is at most",
        DynOp::Gt => "is more than",
        DynOp::Gte => "is at least",
    }
}

/// A value alone as people write it; a formula as the formula box takes it.
fn side(e: &DynExpr) -> String {
    match e {
        DynExpr::Value(DynValue::Text(s)) => format!("\"{s}\""),
        DynExpr::Value(v) => value_text(v),
        e => e.to_string(),
    }
}

/// A rule's condition.
pub(super) fn condition_text(c: &DynCondition) -> String {
    let all = |xs: &[DynCondition], word: &str| {
        let one = |x: &DynCondition| match x {
            DynCondition::And(_) | DynCondition::Or(_) => format!("({})", condition_text(x)),
            x => condition_text(x),
        };
        xs.iter().map(one).collect::<Vec<_>>().join(word)
    };
    match c {
        DynCondition::Compare { left, op, right } => {
            format!("{} {} {}", side(left), op_text(*op), side(right))
        }
        DynCondition::IsNull(e) => format!("{} is empty", side(e)),
        DynCondition::And(xs) => all(xs, " and "),
        DynCondition::Or(xs) => all(xs, " or "),
        DynCondition::Not(x) => match &**x {
            DynCondition::IsNull(e) => format!("{} is not empty", side(e)),
            x => format!("not ({})", condition_text(x)),
        },
    }
}

/// How a function is written, and what it gives.
pub(super) fn function_help(f: DynFunction) -> (&'static str, &'static str) {
    use DynFunction as F;
    match f {
        F::Lower => ("lower(text)", "In small letters"),
        F::Upper => ("upper(text)", "In capital letters"),
        F::Trim => ("trim(text)", "Without spaces at both ends"),
        F::Concat => ("concat(a, ' ', b)", "Texts and whole numbers in one text"),
        F::Substr => ("substr(text, 1, 3)", "The first 3 letters"),
        F::Replace => ("replace(text, 'a', 'b')", "Each a becomes b"),
        F::Text => ("text(number)", "A whole number as text"),
        F::Abs => ("abs(number)", "Without the minus"),
        F::Round => ("round(number, 2)", "Rounded to 2 places"),
        F::Coalesce => ("coalesce(a, b)", "The first one that is not empty"),
        F::Nullif => ("nullif(a, b)", "Empty when both are the same, else a"),
        F::Year => ("year(day)", "Such as 2026"),
        F::Quarter => ("quarter(day)", "1 to 4"),
        F::Month => ("month(day)", "1 to 12"),
        F::Week => ("week(day)", "The week of the year, 1 to 53"),
        F::Weekday => ("weekday(day)", "0 is Sunday"),
        F::Day => ("day(day)", "1 to 31"),
        F::Hour => ("hour(time)", "0 to 23"),
        F::Minute => ("minute(time)", "0 to 59"),
        F::Date => ("date(time)", "The day of a date and time"),
        F::StartOfWeek => ("start_of_week(day)", "Its Monday"),
        F::StartOfMonth => ("start_of_month(day)", "The first day of its month"),
        F::StartOfQuarter => ("start_of_quarter(day)", "The first day of its quarter"),
        F::Length => ("length(text)", "How many letters it has"),
        F::Ceil => ("ceil(number)", "The next whole number up"),
        F::Floor => ("floor(number)", "The next whole number down"),
        F::Greatest => ("greatest(a, b)", "The largest one"),
        F::Least => ("least(a, b)", "The smallest one"),
        F::StartOfYear => ("start_of_year(day)", "The first of January"),
    }
}

/// One step of the history of a `what`, such as "Added the column price".
pub(super) fn step_text(step: &DynStep, what: &str) -> String {
    use DynStep as S;
    match step {
        S::CreateTable => format!("Made the {what}"),
        S::DropTable => format!("Dropped the {what}"),
        S::RenameTable { to } => format!("Renamed the {what} to {to}"),
        S::AddColumn(c) => format!("Added the column {c}"),
        S::DropColumn(c) => format!("Dropped the column {c}"),
        S::RenameColumn { from, to } => format!("Renamed the column {from} to {to}"),
        S::ChangeType(c) => format!("Changed the type or length of {c}"),
        S::ChangeNullable(c) => format!("Changed whether {c} is required"),
        S::ChangeDefault(c) => format!("Changed the default of {c}"),
        S::ChangeUnique(c) => format!("Changed whether two rows may have the same {c}"),
        S::ChangeOnDelete(c) => format!("Changed what a delete does to {c}"),
        S::ChangeRules(c) => format!("Changed what {c} takes"),
        S::AddIndex(i) => format!("Added the index {i}"),
        S::DropIndex(i) => format!("Dropped the index {i}"),
        S::AddCheck(c) => format!("Added the rule {c}"),
        S::DropCheck(c) => format!("Dropped the rule {c}"),
        S::ChangeSoftDelete => "Changed how rows are deleted".to_owned(),
        S::ChangeQuery => "Changed the question".to_owned(),
        S::ChangeTriggers => "Changed what the database writes by itself".to_owned(),
    }
}

/// The crate writes for people who read specs; the forms call it "required".
fn plain(why: &str) -> String {
    let why = why
        .replace(
            "must be nullable or have a default",
            "needs a default, or may not be required",
        )
        .replace("so it must be nullable", "so it may not be required")
        .replace("needs lowercase letters", "has capital letters")
        .replace("its `having`", "the filter of the groups");
    let mut chars = why.chars();
    let first = chars.next().map(|c| c.to_uppercase().to_string());
    format!("{}{}.", first.unwrap_or_default(), chars.as_str())
}

/// About a view or a summary table that is older than an option of the app.
pub(super) const HIDDEN: &str =
    "Its question reads a column that the app hides now. What came from it is not shown, and a \
     summary table is not refreshed. Change the question.";

/// The status and plain words for `e`. What the database said goes to the log only.
pub(super) fn explain(e: &DynModelError) -> (StatusCode, String) {
    use DynModelError as E;
    let conflict = |why: String| (StatusCode::CONFLICT, why);
    let wrong = |why: String| (StatusCode::UNPROCESSABLE_ENTITY, why);
    match e {
        E::Exists { table } => {
            conflict(format!("The name `{table}` is taken. Choose another one."))
        }
        E::NameUsedBefore { table } => conflict(format!(
            "`{table}` was the name of a dropped table, and people may still have rights to it. \
             Choose another name."
        )),
        E::Busy { .. } => conflict(
            "The table is in use, or another change is running. Wait a minute and try again."
                .to_owned(),
        ),
        E::Limit { what, limit } => {
            conflict(format!("You have reached the limit of {limit} {what}."))
        }
        E::HalfDone { table, .. } => conflict(format!(
            "The database stopped before `{table}` was done. Open the table from the list, where \
             it is \"Not finished\", and press \"Try again\"."
        )),
        E::StillUsed { what, by } => conflict(format!(
            "`{what}` is still used by: {}. Remove that first.",
            by.join(", ")
        )),
        E::NameTaken { name, by } => conflict(format!(
            "The name `{name}` is used by {by}. Choose another one."
        )),
        E::Breaks { by, why, .. } if why.is_empty() => {
            conflict(format!("After this change, {by} could not read it."))
        }
        E::Breaks { by, why, .. } => {
            conflict(format!("After this change, {by} could not read it: {why}."))
        }
        E::HiddenColumn { .. } => conflict(HIDDEN.to_owned()),
        E::Refreshed { .. } => {
            conflict("The table was refreshed while it was read. Read it again.".to_owned())
        }
        E::Stale { .. } => conflict(
            "Someone else changed this table a moment ago. Look at it again, then repeat your \
             change."
                .to_owned(),
        ),
        E::Drifted { .. } => {
            tracing::warn!(target: "rustango::dynmodels", error = %e, "table page");
            conflict(
                "The table was changed outside these pages, so it can only be dropped here. Ask \
                 the person who runs the database; the log has the details."
                    .to_owned(),
            )
        }
        E::WouldLoseData { .. } => conflict("This change can lose data.".to_owned()),
        E::NotFound { .. } | E::UnknownField { .. } => (
            StatusCode::NOT_FOUND,
            "This is not there any more. Someone may have dropped it.".to_owned(),
        ),
        E::InvalidSpec { why, .. } => wrong(plain(why)),
        E::ReservedTable { .. } | E::RegisteredTable { .. } | E::InvalidName { .. } => {
            wrong("This name cannot be used. Choose another one.".to_owned())
        }
        E::Ddl { .. } => {
            tracing::error!(target: "rustango::dynmodels", error = %e, "table page");
            wrong(
                "The database refused this, and nothing was changed. Do the rows fit the new \
                 rule? The log has the reason."
                    .to_owned(),
            )
        }
        E::TenantLimit { .. } => {
            tracing::warn!(target: "rustango::dynmodels", error = %e, "table page");
            conflict(
                "You have changed your tables very often. They go on working, but no more changes \
                 fit until the person who runs the server starts it again."
                    .to_owned(),
            )
        }
        E::TooSlow { seconds, .. } => wrong(format!(
            "The answer took longer than {seconds} seconds, so the database stopped. Ask for fewer \
             rows: add a filter, or take fewer links."
        )),
        E::Forbidden { why, .. } => (StatusCode::FORBIDDEN, plain(why)),
        E::UnknownFormat { .. } => conflict(
            "A newer version of the app made this table. This one cannot show it.".to_owned(),
        ),
        e if e.__is_try_later() => {
            tracing::error!(target: "rustango::dynmodels", error = %e, "table page");
            let why = "The database is busy or away. Try again in a moment.";
            (StatusCode::SERVICE_UNAVAILABLE, why.to_owned())
        }
        e => {
            tracing::error!(target: "rustango::dynmodels", error = %e, "table page");
            let why = "The database did not answer as expected. The log has the reason. On a new \
                       database, run `manage dynmodels sync`, then migrate.";
            (StatusCode::INTERNAL_SERVER_ERROR, why.to_owned())
        }
    }
}

/// What a person calls a thing of this `kind`.
pub(super) fn what_is(kind: &str) -> &'static str {
    match kind {
        "view" => "view",
        "summary" => "summary table",
        "old_rows" => "table of old rows",
        _ => "table",
    }
}
