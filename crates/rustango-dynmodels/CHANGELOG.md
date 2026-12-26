# Changelog

All notable changes to `rustango-dynmodels`. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). The crate has its own version number.

## [0.1.1] — 2026-12-25

### Fixed

- Two workers that start the same `CsvImport` with `resume_as` at one moment no longer save its first rows twice. The
  later one gets `DynModelError::Busy`.

## [0.1.0] — 2026-12-24

The first version as a crate of its own. It needs rustango 0.99.

### Added

- `Console` (feature `console`): people make tables on the admin page "Warehouse", with typed columns and links to other
  tables, and work with the rows in the admin's own pages. The maker gets the new table's four codenames. Each write is in
  the audit log, and secret columns are on no page. `Console::sync_permissions` lists the codenames of tables made in code.
  The feature `admin-staff` adds staff logins.
- The admin calculates: a formula box for a calculated column, a rule, and an index over some rows (not on MySQL and
  MariaDB). It lists the columns and functions, shows the result for the first rows before anything is saved, and marks the
  word that is wrong.
- The admin imports a CSV file: upload, choose the columns, look at the wrong rows, then a job saves all rows or the good
  ones, or updates rows by a unique column. The page shows how far it is and can go on after a stop. It needs
  `Console::storage` and `Console::jobs`; `Console::max_upload` is 20 MB. The new table `dyn_upload` keeps the uploads: run
  `manage dynmodels sync` and migrate.
- The import asks for the person's rights again before the first row and on each new try, and follows a table or a column
  that got another name. A table with the app's own rules for single rows has no import.
- The admin asks questions: people make a view or a summary table in one form, with links to follow, columns, formulas,
  date groups, totals, filters, order and a limit, and look at the first 20 rows before they save. A person asks only the
  tables they may view, and none with the app's own rules for single rows. The answer has a list to read, sort, filter and
  export, and no page that writes.
- A summary table is refreshed on its page: now, after an import, or every hour, day or week with the feature `schedules`
  and `Console::schedules`. The page tells the last refresh and why one failed. `Console::jobs` runs the refreshes too.
- `Console::options` takes `ReflectOptions` for the admin: `skip`, `secret`, `read_only` and `soft_delete` hold in lists,
  search, forms, exports, imports and questions. Tables without such a column are served as they are, and nobody renames
  or drops such a column on the pages. They also hold for views, summary tables and old rows kept before.
- The form of a new table has "Only these texts" too, one text on each line, so a text may hold a comma. A column form
  that is saved as it was changes nothing.
- Imports and refreshes are also queued when the app wraps its queue, such as in `traced_queue`: what `Console::jobs` was
  given stands in.
- The start page "Warehouse" lists tables, views, summary tables and the newest imports, with what runs or failed on top.
- The admin exports the rows a list shows as a CSV file, safe to open in a spreadsheet. It is sent while it is read.
  A view goes out in one go, up to 100,000 rows. A summary table that is refreshed meanwhile ends the file with an error.
- An import offers the column that marks a deleted row only to people who may delete rows.
- Two people who save the same table at once: the second is told to look again, and overwrites nothing.
- `ReflectOptions::audit(&[..])` and `audit_all()` write each change of a row by code or REST to the audit log, in the
  transaction of the write. Rows that go or change through a link get entries too. Off by default; the admin always logs.
  `DynTables::options` and `Console::options` set it for all their tables.
- Deleting a row asks for the rights on the rows behind its links: `delete` where they go along, `change` where their link
  is emptied, in the admin and over REST. "Delete selected" lists those rows.
- REST answers 404 for a table a signed-in caller may not view, as the admin does. Whoever may view it and lacks the right
  gets 403, and nobody signed in gets 401.
- An import in the admin writes one audit entry for the file with its last rows, or one per row when the table is audited.
  The entry of a changed table is written with the end of that change, so a failed one can be finished.
- A wrong row of a `CsvReport` says why in plain words, not in those of the database.
- The history on a table's page also shows who was let in and who was not any more, read from the audit log, to people who
  may change the table or read that log. The choice who may see a table is shown only to those who may change it.
- A row that breaks a rule is told which one, by its name and formula, in the admin and in the REST API. The database's own
  words stay in the log.
- Names the pages make for indexes and rules follow a rename of the table or a column, and so do the database's own names
  for links and unique columns. So a new table may have the old name and all the same parts. Names chosen in code stay.
- REST (`DynAccess::Codenames`): a link to a table whose `{table}.view` the caller lacks takes no new value. Every key gets
  the same answer, so nobody learns which rows are there.
- The console also changes tables: add, change, rename and drop columns, indexes and rules, rename or drop the table, link
  two tables, and finish or undo a change that stopped. Each page shows the history. A change that loses data asks first.
- "Who may see and edit this": the maker shares a table with a role, all choices saved or none. A person sees only the
  tables they may view.
- A link column has the admin's list of rows, and lists show the linked row's name, if the reader may view that table. For
  others the field is closed, and the form tells nobody which rows are there.
- The feature `tables`: `TableEditor` makes and changes real tables while the app runs, with columns, relations, link
  tables, indexes and checks. A change that may lose data is refused without `DataLoss::Allow`. Each change is in a history,
  and a change that stopped half way on MySQL or MariaDB can go on (`resume`) or go back (`undo`).
- The rights people hold on a table (`{table}.view` and the like) are deleted with it and renamed with it, in the
  transaction that records the change. In an app with its own permission source a dropped name is not used again.
- Calculated columns: `DynModelSpec::calculated` and `TableEditor::set_formula`. `DynExpr::parse` and
  `DynCondition::parse` read a text such as `round(price * qty, 2)`, and `Display` writes it back. The formula knows its
  type (`DynExpr::result`).
- Joins: `DynQuerySet::join` and `left_join` follow a foreign key. Its columns are filtered, sorted, grouped by and read
  as `customer.city`, and `columns` picks what a row holds.
- `CsvImport` guesses the types of a CSV file, previews it with problems by line number, and inserts or updates its rows:
  all or the good ones, also in a job, where it goes on after a crash. `CsvExport` writes a query as a file that is safe
  to open in a spreadsheet. The new table `dyn_import` keeps how far an import is.
- `DynModel::insert_many`, `upsert_many` by a unique key, and `DynQuerySet::update` write many rows in one call. An
  `upsert_many` never writes to a soft-deleted row: it answers `DynModelError::Deleted`.
- `DynModel::get_or_create` and `update_or_create` find a row by a unique key or make it, and say which. Two calls at once
  make one row. `insert_missing` skips the rows that are there, and `update_many` gives each row its own values by its key.
- `insert_many_on`, `upsert_many_on`, `insert_missing_on`, `update_many_on`, `get_or_create_on` and `update_or_create_on` work
  in a transaction you opened. A refused row takes back only its own call.
- A wrong row of many always has its number (`DynModelError::Row`), also when the database refuses it: a broken rule, a
  double value, a missing link.
- `DynColumn::validator("email")` and the other validators of a model, on a runtime column. Code, REST, the CSV import and
  the admin form ask them.
- `DynQuerySet::defer` reads every column but some. Date parts and JSON keys work on a joined column
  (`customer.joined__year`).
- With `?` in a handler a refused value answers as `DynRouter` does: 422 with the field, 400 or 409, and 503 when the
  database is away. It was a 500. A broken rule about one column is a 422 with the field in `details`, in REST too.
- New errors: `BrokenRule`, `StillReferenced`, and `MissingRule` for a check in a spec that the live table does not have.
  Before, such a check was ignored.
- `DynModelError::table_changed` is also `true` after a column got another type.
- `DynQuerySet::update` also takes formulas: `update(&[("stock", DynExpr::parse("stock - 3")?)], pool)` with
  `where_(DynCondition::parse("stock >= 3")?)` is one statement and gives how many rows changed. `update_on` runs it in a
  transaction.
- A table that changes answers with its old shape as long as it can, else 503 with `Retry-After`, in REST and in the
  admin, never 404. App code asks `DynModelError::table_changed`.
- `DynModel::schema()` works in the ORM's own queries for schema tenants too.
- Views and summary tables: `TableEditor::create_view` and `create_summary` make them from a `DynQuerySpec`, a question as
  data with joins, formulas, totals, filters, order and limit. `preview` shows its first rows and `change_query` changes it.
  They follow a renamed table or column, and what they read is not dropped (`StillUsed`).
- Formulas with a name: `TableEditor::create_function`, `change_function` and `drop_function` keep a `DynFormula` such as
  `margin(price, cost)`, and `functions().await?.parse(..)` reads texts that call it. On PostgreSQL it is a function too.
  The new table `dyn_function` holds them.
- `TableEditor::set_touched` lets the database note the time of each write, and `keep_old_rows` lets it copy each row to a
  table of its own before an update or a delete, whoever writes. `forget_old_rows` deletes the ones that are too old.
  A column that comes back never gets the place of an older one, also after `stop_keeping`, and a new table never goes on
  with the old rows of a dropped one (`Exists`).
- `change_function` changes nothing when rows would break a rule, a table was changed outside, another tool's view reads a
  column, or too few changes are left for today. Summary tables follow in the right order and are filled again. On
  PostgreSQL the function is replaced in its place, so other tools keep their views and rights.
- `DynReader`: `preview`, `create_view`, `create_summary` and `change_query` ask what the caller may read. A person sees
  only the tables and columns that `DynSpecs::served` shows them, else `DynModelError::Forbidden`.
- `DynModelSpec::soft_delete` marks deleted rows. Reads, joins, previews, views and refreshes leave them out, unless the
  query says `with_deleted`.
- One tenant can fill at most half of the memory for table shapes: `DynModelError::TenantLimit`. Its known tables and the
  other tenants go on.
- The database itself stops a preview after 10 seconds and a refresh after 10 minutes, one on SQLite.
- `TableEditor::refresh`, `refresh_summary` and the job `RefreshSummary` (feature `jobs`) fill a summary table. Readers see
  the old rows until the new ones are all there, a failed refresh keeps them, and `last_refresh` tells its age and error.
- `length`, `ceil`, `floor`, `greatest` and `least` in formulas, the same on every database.
- `TableEditor::check` tells whether a table is still what its spec says, also its formulas. `set_formula` repairs one.
- `manage dynmodels sync` writes the crate's migrations for its models `DynTable` and `DynChange` into the project.
- `DynColumn` takes `auto`, `unique`, `default`, `decimal`, `references` and `choices`, and `DynModelSpec` takes `indexes`
  and `checks`. A spec saved before still reads.
- `DynModelSpec::validate` checks a spec without a database, and `plan` gives the steps between two specs.
- `DynModel::value_from_text` reads a text from a form or a CSV file as the column's type.
- `DynSpecs::load` is public. A `DynSpecSource` may say which rows are served (`servable`).
- Totals and groups: `DynQuerySet::values(&[..])` or `aggregate()`, then `annotate` with a function of `aggregates`
  (`count_all`, `count`, `count_distinct`, `sum`, `avg`, `min`, `max`), `having`, `order_by`, `limit` and `offset`. The
  value types are the same on every database, and a total that does not fit is an error. Rust only, no REST endpoint.
- `insert`, `update`, `delete` and their `_on` forms work in a spawned task and in a job: their futures are `Send`.
- `DynView::customize` sets the page size and its cap, the deepest offset, the count, cursor pages and the
  default order of a view. It also sets throttles, drops single write routes, caps a bulk create and adds row filters.
  It cannot change the codenames.
- A `POST`, `PUT` or `PATCH` that would leave a row outside a filter backend answers 403 and saves nothing. On any other
  `ViewSet` this stays as it was.
- The framework's own tables are refused after any leading underscores too, such as `__rustango_migrations__`.
- A table name may hold `__`. A column name still may not; `DynIdent::column` checks one.
- A table with a composite key or no key gives a query-only model: queries, counts and filtered deletes work, and a call
  by key is `NoSinglePrimaryKey`.

### Fixed

- A server whose connections knew a table before another server changed the type of a column gave a database error
  (`22P03` on PostgreSQL). The SQL of a runtime table now names the table's shape in a comment, so no old statement is used.
- A resolver that decides per caller no longer has one caller's view (fields, write routes, row filters) served to the
  next one. The router now compares everything in a view, and keeps up to 8 different views per table.
- One `DynRouter` mounted at two prefixes serves both. The second one answered 404.

### Changed

- An error that names the model says the table's name. It was an internal name such as `__dyn:orders@1a2b3c`.
- The code moved here from `rustango::dynmodel` (feature `dyn_models`). Names stay the same.
- `DynModel::pk` returns an `Option`: `None` for a query-only model. The reflection of such a table was an error.
- `insert_on`, `update_on` and `delete_on` return a boxed future.
- The log target is `rustango_dynmodels`. It was `rustango::dyn_models`.
