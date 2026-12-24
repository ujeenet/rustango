//! The app's own tables. Each tenant has its own copy.

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use rustango::prelude::*;
use rustango::sql::ForeignKey;
use rustango::TextEnum;

#[derive(TextEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[text_enum(rename_all = "snake_case")]
pub enum Status {
    New,
    Waiting,
    Running,
    Done,
    Failed,
}

/// One CSV file on its way into a table.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "wh_import",
    display = "name",
    verbose_name = "CSV import",
    verbose_name_plural = "CSV imports",
    permissions,
    extra_permissions = "run:Can start an import",
    admin(
        list_display = "id, name, target, status, done_lines, bad_lines, created_at",
        list_filter = "status, target",
        ordering = "-id",
        fieldsets = "File: name, target, csv | Progress: status, done_lines, bad_lines, problems",
        readonly_fields = "status, done_lines, bad_lines, problems",
        formfield_overrides = "csv: textarea"
    )
)]
pub struct CsvImport {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 100)]
    pub name: String,
    #[rustango(
        max_length = 63,
        help_text = "The table in the database, such as ud_orders."
    )]
    pub target: String,
    #[rustango(help_text = "The first line holds the column names.")]
    pub csv: String,
    #[rustango(text_enum, max_length = 16, default = "'new'")]
    pub status: Status,
    /// Lines handled so far, good and bad. A restarted job goes on from here.
    #[rustango(default = "0")]
    pub done_lines: i64,
    #[rustango(default = "0")]
    pub bad_lines: i64,
    /// Why it failed, or the first bad lines.
    #[rustango(default = "''")]
    pub problems: String,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
}

/// A question asked again every day: the totals of a table per group.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "wh_summary",
    display = "name",
    verbose_name = "summary",
    verbose_name_plural = "Summaries",
    permissions,
    extra_permissions = "run:Can build a summary",
    admin(
        list_display = "name, source, group_column, value_column, built_at, problem",
        readonly_fields = "built_at, problem",
        ordering = "name"
    )
)]
pub struct Summary {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 100, unique)]
    pub name: String,
    #[rustango(
        max_length = 63,
        help_text = "The table in the database, such as ud_orders."
    )]
    pub source: String,
    #[rustango(max_length = 63, help_text = "One line for each value of this column.")]
    pub group_column: String,
    #[rustango(max_length = 63, help_text = "The number column to add up.")]
    pub value_column: String,
    pub built_at: Option<DateTime<Utc>>,
    #[rustango(default = "''")]
    pub problem: String,
}

/// One group of a [`Summary`].
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "wh_summary_line",
    display = "group_value",
    verbose_name = "summary line",
    verbose_name_plural = "Summary lines",
    permissions,
    admin(
        list_display = "summary, group_value, row_count, total, average",
        list_filter = "summary",
        ordering = "summary, group_value"
    )
)]
pub struct SummaryLine {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(on_delete = "cascade")]
    pub summary: ForeignKey<Summary>,
    pub group_value: Option<String>,
    pub row_count: i64,
    pub total: Option<Decimal>,
    pub average: Option<f64>,
}
