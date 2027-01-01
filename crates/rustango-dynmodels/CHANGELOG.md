# Changelog

All notable changes to `rustango-dynmodels`. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). The crate has its own version number.

## [Unreleased]

## [0.1.3] — 2027-01-01

It needs rustango 0.99.6.

### Added

- `objects().with_trashed()` and `.only_trashed()` read soft-deleted rows.
- `restore` takes a row out of the trash, `force_delete` deletes it for good. Both have an `_on` form and write the audit log.
- `distinct()` gives each different row once, by the columns you read.
- `last()` and `last_on()`, and `paginate(page, per_page, &pool)`, which gives the rows and the total.
- Row locks: `select_for_update()`, `skip_locked()` and `nowait()`. SQLite has none and logs a warning.
- The errors `DynModelError::NoSoftDelete` and `TotalsError::Distinct`.

### Changed

- Totals keep an `order_by` set on the query before. A column that is not in the result is refused; before, the order was dropped.

### Fixed

- `manage dbmigrate apply` works on a project that made the crate's tables on engine v1. Before, it stopped because the tables exist.

## [0.1.2] — 2026-12-31

It needs rustango 0.99.5.

### Fixed

- The import page shows your own recent files, a superuser sees all, and dropping an index or a rule asks first.
- A CSV export also defuses a cell that starts with a wide `＝`, `＋`, `－` or `＠`.
- A write that sets the soft-delete mark returns the row. Before, the row was saved and the write answered with an error.
- A change to a table keeps a label that was set while the change ran.
- A table that a newer version of the app points at cannot be dropped or renamed by an older one.
- A formula that ends after `round(` or another function's `(` gets an error message. Before, the request panicked.
- SQLite: an insert into a column that was dropped meanwhile reports a changed table.
- A busy or lost database answers `503` with `Retry-After`, not `500`.
- Enter in a text field saves the form, or looks at the file again. Before, it pressed the first button.
- Import: the upload time says it is UTC, and file sizes are rounded.

## [0.1.1] — 2026-12-25

### Fixed

- Import: two workers resuming one `CsvImport` with `resume_as` save rows once; the later gets `DynModelError::Busy`.

## [0.1.0] — 2026-12-24

The first version as a crate of its own; it needs rustango 0.99.

### Breaking changes

- The code moved from `rustango::dynmodel` (feature `dyn_models`); names stay the same.
- `DynModel::pk` returns an `Option`, `None` for a query-only model.
- `insert_on`, `update_on` and `delete_on` return a boxed future.
- The log target `rustango::dyn_models` is now `rustango_dynmodels`.

### Added

- Console: `Console` (feature `console`) lets people make tables, with typed columns and links, on the "Warehouse" admin page.
- Console: rows are edited in the admin's own pages, writes are audited, and secret columns are on no page.
- Console: the maker gets a new table's four codenames; `Console::sync_permissions` lists codenames of code-made tables.
- Console: feature `admin-staff` adds staff logins.
- Console: add, change, rename, drop and link columns, indexes, rules and tables, and finish or undo stopped changes.
- Console: each page shows the history, and a change that loses data asks first.
- Console: a maker shares a table with a role, and people see only tables they may view.
- Console: the table history shows who gained or lost access, to people who may change it or read the audit log.
- Console: only people who may change a table see who may view it.
- Console: link columns list rows and show linked names only to readers who may view that table.
- Console: a formula box for calculated columns, rules and partial indexes (not MySQL or MariaDB) previews results and marks errors.
- Console: the new table form offers "Only these texts", one per line, so texts may hold commas.
- Console: saving a column form unchanged changes nothing.
- Console: two people saving one table at once: the second is told to look again.
- Console: index and rule names, and database link and unique names, follow table and column renames; code-chosen names stay.
- Console: a row that breaks a rule names the rule and formula, in admin and REST; database text stays in logs.
- Console: the "Warehouse" start page lists tables, views, summary tables and newest imports, with running or failed first.
- Console: `Console::options` takes `ReflectOptions`; `skip`, `secret`, `read_only` and `soft_delete` apply to every admin page.
- Console: those options also apply to views, summary tables and kept old rows, and protect columns from rename or drop.
- Import: CSV upload, column choice, wrong-row review, then a job saves all or good rows, or updates by unique column.
- Import: needs `Console::storage` and `Console::jobs`; `Console::max_upload` is 20 MB.
- Import: progress shows on the page and a stopped import can continue.
- Import: the new table `dyn_upload` keeps uploads; run `manage dynmodels sync` and migrate.
- Import: rights are checked again before the first row and each retry, and renamed tables or columns are followed.
- Import: tables with the app's own single-row rules have no import.
- Import: the soft-delete column is offered only to people who may delete rows.
- Import: the admin writes one audit entry per file, or one per row for audited tables; failed changed-table entries can be finished.
- Import: wrong rows in a `CsvReport` are explained in plain words.
- Import: `CsvImport` guesses types, previews problems by line number, and inserts or updates all or good rows, also in jobs.
- Import: `CsvImport` jobs resume after a crash, and the new table `dyn_import` keeps progress.
- Export: admin exports listed rows as spreadsheet-safe CSV; views export up to 100,000 rows.
- Export: a summary table refreshed during export ends the file with an error.
- Export: `CsvExport` writes a query as a spreadsheet-safe file.
- Questions: the admin builds views and summary tables with joins, formulas, date groups, totals, filters, order and limit.
- Questions: the first 20 rows show before saving, and answers can be read, sorted, filtered and exported, not written.
- Questions: people ask only tables they may view, without app single-row rules.
- Questions: summary tables refresh now, after an import, or on a schedule with feature `schedules` and `Console::schedules`.
- Questions: the page shows the last refresh and why one failed; `Console::jobs` runs refreshes.
- Jobs: imports and refreshes work with a wrapped queue, such as `traced_queue`.
- Audit: `ReflectOptions::audit(&[..])` and `audit_all()` log code and REST row changes, including through links, in the write's transaction.
- Audit: off by default in code and REST, always on in the admin; `DynTables::options` and `Console::options` set all tables.
- Auth: deleting a row needs `delete` or `change` on linked rows it removes or empties, in admin and REST.
- Auth: "Delete selected" lists those linked rows.
- REST: a signed-in caller without view gets 404, a viewer lacking the right 403, anonymous 401.
- REST: with `DynAccess::Codenames`, links to tables without `{table}.view` take no new value.
- REST: a `POST`, `PUT` or `PATCH` leaving a row outside a filter backend answers 403 and saves nothing.
- REST: `DynView::customize` sets page size and cap, offset limit, count, cursor pages and default order.
- REST: `DynView::customize` also sets throttles, drops single write routes, caps bulk create and adds row filters, not codenames.
- Tables: feature `tables` adds `TableEditor` to create and change tables, relations, link tables, indexes and checks at runtime.
- Tables: a data-losing change needs `DataLoss::Allow`, and changes are kept in a history.
- Tables: a change stopped on MySQL or MariaDB can `resume` or `undo`.
- Tables: `{table}.view` and other rights are renamed or deleted with the table; custom permission sources never reuse dropped names.
- Tables: a changing table serves its old shape, else 503 with `Retry-After`, never 404; see `DynModelError::table_changed`.
- Tables: `DynModelError::table_changed` is also `true` after a column type change.
- Tables: `TableEditor::check` tells whether a table still matches its spec and formulas; `set_formula` repairs one.
- Tables: `TableEditor::set_touched` records write times, and `keep_old_rows` copies rows before update or delete.
- Tables: `forget_old_rows` deletes expired copies; `stop_keeping` ends copying.
- Tables: returning columns never reuse an older place, and a new table refuses a dropped table's old rows (`Exists`).
- Tables: framework table names are refused even after leading underscores, such as `__rustango_migrations__`.
- Tables: table names may hold `__`, column names may not; `DynIdent::column` checks one.
- Tables: composite-key and keyless tables give query-only models; calls by key return `NoSinglePrimaryKey`.
- Formulas: `DynModelSpec::calculated` and `TableEditor::set_formula` add calculated columns.
- Formulas: `DynExpr::parse`, `DynCondition::parse`, `Display` and `DynExpr::result` read, write and type formulas.
- Formulas: `length`, `ceil`, `floor`, `greatest` and `least` behave the same on every database.
- Formulas: `TableEditor::create_function`, `change_function` and `drop_function` manage named `DynFormula`s, stored in `dyn_function`.
- Formulas: `functions().await?.parse(..)` reads texts that call them; PostgreSQL also gets a real function.
- Formulas: `change_function` refuses rule-breaking rows, outside table changes, columns other tools' views read, or exhausted daily changes.
- Formulas: `change_function` refills summary tables in order; PostgreSQL keeps other tools' views and rights.
- Views: `TableEditor::create_view` and `create_summary` use a `DynQuerySpec`; `preview` and `change_query` show and change it.
- Views: they follow renames, and dropping what they read is refused with `StillUsed`.
- Views: `DynReader` `preview`, `create_view`, `create_summary` and `change_query` see only what `DynSpecs::served` shows.
- Views: unreadable tables or columns return `DynModelError::Forbidden`.
- Views: `TableEditor::refresh`, `refresh_summary` and job `RefreshSummary` (feature `jobs`) fill summary tables.
- Views: readers see old rows until a refresh completes; `last_refresh` gives age and error.
- Views: the database stops a preview after 10 s and a refresh after 10 min (SQLite: 1 min refresh).
- ORM: `DynQuerySet::join` and `left_join` follow foreign keys; columns read as `customer.city`, picked with `columns`.
- ORM: `DynQuerySet::values(&[..])` or `aggregate()` with `annotate`, `having`, `order_by`, `limit` and `offset` gives totals (Rust only).
- ORM: `aggregates` has `count_all`, `count`, `count_distinct`, `sum`, `avg`, `min`, `max`; overflow is an error.
- ORM: `DynModel::insert_many`, `upsert_many` and `DynQuerySet::update` write many rows in one call.
- ORM: `upsert_many` never writes soft-deleted rows and returns `DynModelError::Deleted`.
- ORM: `DynModel::get_or_create` and `update_or_create` find or create by unique key and report which.
- ORM: `insert_missing` skips existing rows, and `update_many` gives each row its own values by key.
- ORM: `insert_many_on`, `upsert_many_on`, `insert_missing_on`, `update_many_on`, `get_or_create_on` and `update_or_create_on` run in your transaction.
- ORM: a refused row in those calls rolls back only its own call.
- ORM: a wrong row in a bulk write reports its number (`DynModelError::Row`).
- ORM: `DynQuerySet::update` takes formulas, such as `DynExpr::parse("stock - 3")?` filtered by `DynCondition::parse(..)`; `update_on` too.
- ORM: `DynQuerySet::defer` skips columns; date parts and JSON keys work on joined columns.
- ORM: `insert`, `update`, `delete` and their `_on` futures are `Send`.
- ORM: `DynModel::schema()` works in ORM queries for schema tenants.
- ORM: `DynModelSpec::soft_delete` marks deleted rows, left out of reads and views unless `with_deleted`.
- Errors: `?` in handlers maps refusals to 422 (with field), 400, 409 or 503; rule errors name the field in `details`.
- Errors: new `BrokenRule`, `StillReferenced` and `MissingRule` (spec check absent from the live table).
- Schema: `DynColumn` takes `auto`, `unique`, `default`, `decimal`, `references` and `choices`.
- Schema: `DynModelSpec` takes `indexes` and `checks`; older saved specs still read.
- Schema: `DynColumn::validator("email")` and other model validators apply in code, REST, CSV import and admin.
- Schema: `DynModelSpec::validate` checks a spec without a database, and `plan` gives steps between specs.
- Schema: `DynModel::value_from_text` reads form or CSV text as the column's type.
- Schema: `DynSpecs::load` is public, and a `DynSpecSource` may say which rows are served (`servable`).
- Schema: `manage dynmodels sync` writes migrations for `DynTable` and `DynChange`.
- Tenants: one tenant fills at most half the table-shape memory, else `DynModelError::TenantLimit`.

### Changed

- Errors naming a model use the table's name.

### Fixed

- PostgreSQL: a column type changed by another server no longer causes `22P03` from old statements.
- REST: per-caller resolver views are no longer shared between callers; up to 8 views are kept per table.
- REST: one `DynRouter` mounted at two prefixes serves both.
