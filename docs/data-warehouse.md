# Build a data warehouse

A **data warehouse** is a set of tables that people make to answer questions. Which customers bought the most? How much
did we sell last week? The tables change often, because the questions change often.

With rustango your users can make these tables while the app runs. Nobody writes SQL, and nobody waits for a release.
Each table is a real table in the database, with real relations, indexes and rules.

A picture: your models are the walls of the house. You draw them once, and moving them takes a plan. The tables on this
page are the shelves. Anyone with a key puts up a new one on Tuesday.

You need the [add-on crate](addon-crates.md) `rustango-dynmodels`, with its feature `tables`.

> **New to a term here?** *tenant*, *migration*, *foreign key* — see the [glossary](glossary.md).

## Table of contents

- [Four words first](#four-words-first)
- [When to use it, and when not](#when-to-use-it-and-when-not)
- [Set it up](#set-it-up)
- [In the admin: click a table together](#in-the-admin-click-a-table-together)
- [Who sees what](#who-sees-what)
- [Make a table](#make-a-table)
- [Link two tables](#link-two-tables)
- [Many to many](#many-to-many)
- [Indexes and rules](#indexes-and-rules)
- [Calculate](#calculate)
- [Let the database write by itself](#let-the-database-write-by-itself)
- [Join two tables](#join-two-tables)
- [Save a question as a view](#save-a-question-as-a-view)
- [Keep the answer in a summary table](#keep-the-answer-in-a-summary-table)
- [Recipes](#recipes)
- [Import a CSV](#import-a-csv)
- [Export a CSV](#export-a-csv)
- [Change a table safely](#change-a-table-safely)
- [Who changed what](#who-changed-what)
- [Several tenants](#several-tenants)
- [A REST API for the tables](#a-rest-api-for-the-tables)
- [What went wrong](#what-went-wrong)
- [Types in each database](#types-in-each-database)
- [Limits](#limits)
- [Backups and `manage` commands](#backups-and-manage-commands)

## Four words first

- **Spec**: the description of a table. Its name, its columns, its rules. It is data, so you can save it or send it as
  JSON.
- **Editor** (`TableEditor`): the one thing that makes and changes tables. It checks the spec, asks the database to do
  the work, and writes down what happened.
- **Prefix**: the first letters of every table made this way, such as `ud_`. It keeps your users away from your own
  tables.
- **Tenant**: one customer of your app, with their own data. An app without tenants has just one database, and everything
  here works there too.

## When to use it, and when not

| You want | Use |
|---|---|
| Tables your users design while the app runs | This page |
| A table you know when you write the code | A normal [model](models.md) with a [migration](migrations-v2.md) |
| To read a table that another program made | [Runtime models](runtime-models.md#reflect-a-table) |

## Set it up

**1. Add the crate.** Name your database, and the feature `tables`:

```toml
[dependencies]
rustango = { version = "0.99", features = ["batteries", "postgres"] }
rustango-dynmodels = { version = "0.1", features = ["postgres", "tenancy", "tables"] }
```

**2. Make its own tables.** `dyn_table` holds the specs, `dyn_change` the history, `dyn_import` how
far an import is, `dyn_upload` the files that people import in the admin, `dyn_refresh` how old a summary table is, and
`dyn_function` the formulas with a name. The first command copies the crate's migrations into your project. The second
one runs them, also for each tenant:

```bash
cargo run -- dynmodels sync
cargo run -- dbmigrate apply
```

On MariaDB the first command writes no files. Run `makemigrations` and then `migrate` there.

**3. Choose the rules** once, in your code:

```rust
use rustango_dynmodels::{DynModelError, TableEditor, TableRules};
use rustango::sql::Pool;

pub fn table_rules() -> Result<TableRules, DynModelError> {
    // Every table your users make is named `ud_…`. One tenant may have 50.
    Ok(TableRules::new("ud_")?.max_tables(50))
}

/// For an app with one database. `by` is the name that goes into the history.
pub fn editor(pool: &Pool, user: &str) -> Result<TableEditor, DynModelError> {
    Ok(TableEditor::new(&table_rules()?, pool)?.by(user))
}
```

> **Check the user first.** The editor does not ask who is calling. Making tables is for people you trust, so test their
> rights before you call it.

## In the admin: click a table together

Your users do not write code. They open the admin and press buttons. The part that draws these pages is called the
**console**. Turn it on with the feature `console`:

```toml
rustango-dynmodels = { version = "0.1", features = ["postgres", "tenancy", "console"] }
```

Then install it once, before the server starts:

```rust
use rustango_dynmodels::{Console, DynModelError};

pub fn turn_the_pages_on() -> Result<(), DynModelError> {
    // Every table made on these pages is named `ud_…`.
    Console::new("ud_")?.install()
}
```

Use `Console::with_rules(table_rules()?)` to give it your own limits. That is all. Now the admin has the page **Warehouse**,
under the heading **Data** in the side menu.

### Make a table and add a row

1. Open **Warehouse** and press **New table**.
2. Give it a name, such as Parts.
3. Fill in one line for each column: a name and a type. You do not make the key, the table gets its `id` by itself.
4. For a link to another table, choose the type "Link to a table". Then choose the table.
5. May a text be only one of a few, such as new, paid and sent? Write them under **Only these texts**, one on each line.
   The form of a row then shows a list.
6. Look at **Who may see and edit this**. Nobody else sees the table until you say so.
7. Press **Create table**.

[![The New table form with four columns and the choice who may see the table](img/warehouse-new-light.png)](img/warehouse-new-light.png)

The admin also has a dark mode:

[![The same form in dark mode](img/warehouse-new-dark.png)](img/warehouse-new-dark.png)

The page of your new table opens. It is a real table now. Press **Add row**, fill in the form and press **Save**. Did you
make a link? Then the form shows a list with the rows of the other table, by name. You never type a number.

[![The page of a table: columns, who may see it, indexes, rules and history](img/warehouse-table-light.png)](img/warehouse-table-light.png)

[![The page of a table in dark mode](img/warehouse-table-dark.png)](img/warehouse-table-dark.png)

### Change it later

Everything is on the page of the table:

| You want to | Press | Good to know |
|---|---|---|
| Add a column | **Add a column** | Are there rows already? Then a required column needs a default. |
| Change or rename a column | **Change** in its line | A shorter text can cut data. The page asks you first. |
| Let the database calculate a column | **Calculate a column** | See [Type a formula](#type-a-formula). |
| Drop a column | **Change**, then **Drop the column…** | Its data goes from every row. |
| Find rows faster | **Add an index** | Choose the columns you search by. |
| Keep wrong rows out | **Add a rule** | Such as: `price` is at least 0. |
| Give the table another name | **Rename** | The rows, the rights and the history come along. So do the names of its indexes and rules. |
| Say who may open it | **Who may see and edit this** | One choice for each role. |
| Drop the table | **Drop the table…** | You see what goes: the rows, the rights. A table that is still used stays. |
| See who did what | Look at **History** | The newest change is at the top. It also tells who may see the table now, and who let them in. |

On the page **Warehouse** there is one more button, **Link two tables**. Use it for [many to many](#many-to-many).

**"Not finished"?** The database stopped in the middle of a change. Open the table and press **Try again**. Or press
**Go back**, and the table is as it was before.

**"Someone else changed this table"?** A colleague was faster. Look at the table again, then repeat your change. Nothing
of theirs is lost.

### Type a formula

Some values nobody should type. The total of an order is its price times its amount. Press **Calculate a column** on the
page of the table, give it a name, and write the formula:

```text
round(price * amount, 2)
```

Beside the box you see the columns you may use, all functions with an example, and how to write a formula. Then press
**Look at the result**. You see the first 10 rows and what the formula gives there. Nothing is saved yet.

[![A formula with its result for the first rows](img/warehouse-formula-light.png)](img/warehouse-formula-light.png)

A typing mistake? The page marks the word and says why:

[![The word amont is marked: there is no such column](img/warehouse-formula-wrong.png)](img/warehouse-formula-wrong.png)

To change the formula later, press **Change** in the line of the column. The database then works out every row again, so
on a big table this takes a while.

The same box is in two more places:

- **Add a rule**: for a rule that the lists cannot say, such as `price >= 0 and price <= list_price * 2`. The look shows
  which rows fit it already.
- **Add an index**: for an index over only some rows, such as `paid = false`. PostgreSQL and SQLite can do it. MySQL and
  MariaDB cannot, so there is no box there.

What a formula can do is in [Calculate](#calculate).

### The start page

**Warehouse** is the page where everything begins. It lists your tables, your saved questions and the newest imports. When
something runs or went wrong, a card at the top says so, with a link to the place.

[![The start page: tables, views, summary tables and imports](img/warehouse-home-light.png)](img/warehouse-home-light.png)

You see only what you may open. Your colleague may have a longer list, or a shorter one.

### Ask a question and save it

What did each customer spend? The orders know the money, the customers know the names. You need both, and no SQL:

1. Open **Warehouse** and press **New view**. Or open the table and press **Ask a question**.
2. Choose the table to start from. Take the one whose rows you want to count. Here that is Orders.
3. Press **Follow a link**, choose Customers, and press **Use this link**. Now you can write `customer.name`.
4. Under **What to show** fill in one line for each column of the answer.
5. Press **Look at the answer**. You see the first 20 rows. Nothing is saved yet, so try as often as you like.
6. Give it a name, choose who may see it, and press **Save it**.

[![The form of a question, with the first rows of its answer above it](img/warehouse-question-light.png)](img/warehouse-question-light.png)

[![The same form in dark mode](img/warehouse-question-dark.png)](img/warehouse-question-dark.png)

These are the parts of the form. Only the first one must be there:

| Part | Example | What it does |
|---|---|---|
| **What to show** | The value: `customer.name` | One column of the answer: a column, or any [formula](#type-a-formula). |
| | Sum: `total` | A total: sum, average, smallest, largest, how many. The other columns then say which rows go together. |
| | The month: `day` | Puts all days of a month in one group. Also day, week, quarter and year. |
| **Only some rows** | `total > 10` | A row counts when every line is true for it. |
| **Only some groups** | `spent > 100` | The same for the finished totals. Use the names of the answer's columns here. |
| **Order** | Sort by `spent`, the largest first | With "only the first rows: 10" you get the top ten. |

A typing mistake? The page says in which line and at which letter, and it keeps all you typed.

You get a **view**. It looks like a table: open its rows, sort and filter them, or export them as CSV. But you can only
read it, because it is an answer and not a list you keep. What a view is, and how to make one in code, is in
[Save a question as a view](#save-a-question-as-a-view).

**Who may ask, and who may read.** You can ask only the tables you may see yourself, and the list has no others. But
everyone you share the view with sees the whole answer, also without a right to the tables behind it. That is useful, and
it is yours to think about: the total of the salaries is fine for everybody, a list of them is not. To change the question
later, a person must see every table in it.

### Keep the answer in the admin

A question over a million rows takes its time, and a view asks it each time you look. So let the database keep the answer:
choose **a summary table** under "Keep the answer?". It looks the same, it is fast, and it is as old as its last refresh.

[![A summary table: its question, the last refresh and the timetable](img/warehouse-summary-light.png)](img/warehouse-summary-light.png)

The card **Refresh** on its page says how old the rows are. There you choose when they become new:

| You want | Do this |
|---|---|
| New rows now | **Refresh now**. A worker does it. Until it is done, everyone sees the older rows. |
| New rows every hour, day or week | **Refresh by itself**, with the time and the time zone, such as 03:00 and Europe/Berlin. |
| New rows after each import | The tick **Also after each import into a table it reads**. |

The timetable and the tick stay when you change the question. Is the schedule switched off on the page of the schedules?
Then it stays off, whatever you save here.

A refresh failed? The card says so, and so does the start page. The older rows stay. The reason is only for people who may
see all tables of the question, because it can quote a value from one of them.

### Import and export rows

**Export** is above the rows of every table you may see. Search or filter first: the file gets the rows the list shows, on
all its pages. The file is safe to open in a spreadsheet. Is it for a program? Then tick the box on the page: every text is
written [as it is](#export-a-csv).

- **The download broke off?** A summary table got new rows in the middle of it. Half of the file would be old and half new,
  so the file ends with an error. Export it again.
- **A view or a table without a number as its key** goes into the file in one go: up to 100,000 rows, in up to 10 seconds.
  Is it more? Filter the list first, or make a summary table of it. Your code has no such limit.

**Import** is there if you may add rows. It takes four steps:

1. **Upload** the CSV file. Its first line has the names of the columns.
2. **Choose** which column of the file goes where. Columns with the same name are found by themselves. The page checks the
   first 1000 rows and tells you which lines are wrong, and why.
3. **Decide.** Is one row wrong? Then save nothing, or save the good rows. Is a row there already? With a column that has no
   two the same, such as an article number, the import can update that row. For this you need the right to change rows.
   The column that marks a row as deleted is only there if you may delete rows, because it puts them in the trash.
4. Press **Import**. A worker does it, and the page shows how far it is. You may close the page. The import goes on.

[![Step 2: the columns of the file, and one wrong row](img/warehouse-import-light.png)](img/warehouse-import-light.png)

At the end you see how many rows are saved, and the first 100 wrong ones with their line and the reason. "Save nothing" and
some rows are wrong? Then you can still press **Save the good rows**, or choose the columns again.

**The server stopped in the middle?** The import goes on by itself. If nothing happens for 10 minutes, the page has the
button **Try again**. It goes on from where it stopped, and saves no row twice.

**Somebody changed the table meanwhile?** A new name of the table or of a column does no harm: the import follows it. A
column that you chose and that is gone stops the import, with a clear text.

**Your rights are asked again** when the worker begins, and each time it goes on. Did you lose the right to add rows, or was
your login turned off? Then no more rows are saved.

Only the person who uploaded a file, and a superuser, can open its import. A link to a table that you may not see is not in
the list of columns, because the answer would tell you which rows are there.

**For the developer.** An import needs two things from your app: a [storage](files.md) for the files, and a
[job queue](jobs.md) in the database:

```rust
use rustango::jobs::JobRegistry;
use rustango::storage::BoxedStorage;
use rustango_dynmodels::{Console, DynModelError};

/// Call it at start, in the servers and in the workers. `disk` must be one that all of them can reach.
pub async fn with_imports(queue: &impl JobRegistry, disk: BoxedStorage) -> Result<(), DynModelError> {
    let console = Console::new("ud_")?.storage(disk).max_upload(50 << 20);
    console.jobs(queue).await;
    console.install()
}
```

`queue` is your `DatabaseJobQueue`, or `TenantJobs` in an app with tenants. `Cli::jobs` and `Cli::tenant_jobs` also show it
to the admin. If you build the router yourself, add the queue as an `Extension`.

Do you put the queue into a type of your own? Give `console.jobs` the queue itself first, and wrap it afterwards.
A worker then takes an import at its next poll.

| Option | What it does | Default |
|---|---|---|
| `storage(disk)` | Where the files wait, in the folder `dyn-imports/`. | None: the page says that it is missing |
| `max_upload(bytes)` | The largest file. A worker holds the whole file in memory. | 20 MB |

- A file is removed when its rows are saved, or when you throw it away. What nobody touches for 7 days goes with the next
  upload.
- Does your app have a body limit, such as `BodyLimitLayer`? Then it must let the file through too.
- An import of a tenant runs in that tenant's queue and uses only that tenant's database.
- Does your app have its own rules for single rows of a table, such as "only your own orders"? Then that table has no
  import. Such a rule asks the request who is there, and a worker has no request. No question can read that table either:
  its answer would show the rows of everyone.
- The rights are asked again for users of the tenant and of the admin. An operator, or a login that only your app knows,
  is asked on the page and not again by the worker.
- A file with far more columns than the table may have is refused.
- With "Save nothing" all rows are saved in one transaction. On SQLite the page shows no progress then, because SQLite lets
  only one write at a time.

**The timetable** needs one thing more: the [schedules](schedules.md) of your app. Turn on the feature `schedules` of
`rustango-dynmodels`, and hand them over:

```rust
use rustango::jobs::DatabaseJobQueue;
use rustango::storage::BoxedStorage;
use rustango_dynmodels::{Console, RefreshSummary};
use rustango_schedules::Schedules;

/// `console.jobs` runs the imports and the refreshes, `schedules` starts a refresh when it is time.
pub async fn with_timetables(
    queue: &DatabaseJobQueue,
    disk: BoxedStorage,
) -> Result<(), Box<dyn std::error::Error>> {
    let schedules = Schedules::new().task::<RefreshSummary>();
    let console = Console::new("ud_")?.storage(disk).schedules(&schedules);
    console.jobs(queue).await;
    schedules.install(queue).await?;
    console.install()?;
    Ok(())
}
```

- Do you have schedules already? Add `.task::<RefreshSummary>()` to them. With tenants use
  `schedules.install_tenant(&jobs)`.
- Each summary table has one schedule. It gets the new name when somebody renames the table on these pages, and it goes
  with the table. After a rename in your own code, choose the time again.
- Without a queue **Refresh now** works too, but the page waits until the refresh is done. That is fine for a small table,
  and long for a million rows.

### A login for the pages

These are the rights a person needs. Give them to a role, on the [permission pages](auth-backends.md#permissions-require_perm):

| Right | What it opens |
|---|---|
| `dyn_table.view` | The page **Warehouse**. It lists only the tables this person may see. |
| `dyn_table.add` | **New table**, **New view** and **New summary table**. Who makes one gets all four rights on it. |
| `dyn_table.change` | Columns, indexes, rules, names, the question, the refresh, and who may see the table. |
| `dyn_table.delete` | **Drop the table…**, together with `ud_parts.delete`. A view or a summary table needs only this one, because its rows can be made again. |
| `ud_parts.view`, `.add`, `.change`, `.delete` | The rows of the table `ud_parts`. |

The choice **Who may see and edit this** writes the last line for you. Only people with `dyn_table.change` see it, because
it names the roles. You can only share what you may do yourself. Later
changes for a role you are in are made by a superuser, so nobody gives rights to themselves. The choices are saved all
together or not at all. With more than 200 roles, the page shows 200 at a time, with a link to the next ones.

**A link to a table you may not see** is closed: the form says why, and an edit keeps what is stored. If every row needs
that link, you cannot add a row. Ask for the right to see the other table.

**Tables made by your code** are on the page too. Their rights must be put on the permission pages once:

```rust
use rustango::sql::Pool;
use rustango::tenancy::TenancyError;
use rustango_dynmodels::Console;

/// After your code made tables, with the pool of the tenant. Safe to repeat.
pub async fn list_the_rights(console: &Console, pool: &Pool) -> Result<(), TenancyError> {
    console.sync_permissions(pool).await
}
```

**A column with a secret**, such as a password, is on none of these pages. Nobody can see it or write it there.

**Your code can hide or lock more columns.** Say it once, and it holds in the list, the search, the form, the files that
go in and out, and the questions:

```rust
use rustango_dynmodels::{Console, DynModelError, ReflectOptions};

pub fn pages_with_options() -> Result<(), DynModelError> {
    let options = ReflectOptions::default()
        .skip(&["old_code"])         // on no page
        .secret(&["card_token"])     // on no page, as a password
        .read_only(&["created_at"])  // shown, but nobody types it
        .soft_delete("deleted_at");  // a deleted row goes to the trash
    Console::new("ud_")?.options(options).install()
}
```

- The options are for every table. A table without such a column is served as it is.
- Nobody can rename or drop these columns on the pages, because your code finds them by name. If your code renames one,
  change the options too. Nobody can give a new column the name of a hidden one either.
- They also count for older views and summary tables. You hide `salary` today, and a view made last week shows it as `pay`?
  Then `pay` is gone from the pages and from REST too, also when it is only a part of a sum. A summary table that reads a
  hidden column is not refreshed any more, and its card says why. Give it another question.
- A filter still works. If a view shows only the people with a high salary, it goes on doing so. Is that too much? Drop it.
- Give the same options to `DynSpecs::options` for REST. There a table without such a column is an error.
- Such a table with `soft_delete` in the options takes no question: a view cannot know the rule. Use
  [the mark in the spec](#deleted-rows) for that.

### Try it

This program starts an admin on your computer, with a new, empty database:

```bash
cd crates/rustango-dynmodels
cargo run --example console --features sqlite,admin-staff,schedules
```

Open <http://127.0.0.1:8098/admin/dyn_table> and sign in as `anna`. She may do everything. Make a table and give the role
"Stock team" the choice "See the rows". Then sign in as `bob` in a private window: he is in that role. The password of
both is `try-the-console`.

## Who sees what

Think of an app with three customers: acme, globex and initech. Each is a [tenant](tenancy.md). At acme somebody makes the
table Parts, and shares it with the role "Stock team" as "See the rows".

| Who | The page Warehouse | The rows of Parts |
|---|---|---|
| The person who made it, at acme | Sees Parts | Sees, adds, changes and deletes them |
| A superuser of acme | Sees every table of acme | Everything |
| The Stock team of acme | Sees Parts | Only looks |
| Others at acme | Parts is not on the list | "Not found", as if there were no such table |
| Everybody at globex and initech | Not there | Not there. They may make their own Parts, with other columns |

[![The same page for a person in the Stock team: no button to change or drop](img/warehouse-reader-light.png)](img/warehouse-reader-light.png)

A link respects this too. Orders may link to Parts, and somebody may see Orders but not Parts. Then the list shows the
plain number, and not the name of the part.

## Make a table

A table needs a name, a key and some columns. The **key** is the column that tells two rows apart. `DynColumn::id` gives
you the usual one: a number that the database counts up.

```rust
use rustango_dynmodels::{DynColumn, DynIdent, DynModelError, DynModelSpec};
use rustango_dynmodels::{DynTable, DynType, TableEditor};

pub async fn make_customers(tables: &TableEditor) -> Result<DynTable, DynModelError> {
    let spec = DynModelSpec::new(
        DynIdent::new("ud_customers")?,
        vec![
            DynColumn::id(DynIdent::column("id")?),
            DynColumn::new(DynIdent::column("name")?, DynType::String).max_length(100),
            DynColumn::new(DynIdent::column("email")?, DynType::String).max_length(200).unique(),
            DynColumn::new(DynIdent::column("city")?, DynType::String).max_length(80).nullable(),
            DynColumn::new(DynIdent::column("joined")?, DynType::DateTime).default_now(),
        ],
    );
    // The second text is the name for people.
    tables.create(&spec, "Customers").await
}
```

When `create` returns `Ok`, the table exists. When it returns an error, there is no table and nothing was saved. There is
no state in between that you must clean up on PostgreSQL and SQLite. MySQL is the special one, see
[a half-done change](#a-half-done-change).

Now add some rows. A row goes in and comes out as JSON:

```rust
use rustango_dynmodels::{DynModelError, DynRow, ReflectOptions, TableEditor};
use serde_json::json;

pub async fn first_customers(tables: &TableEditor) -> Result<Vec<DynRow>, DynModelError> {
    let customers = tables.model("ud_customers", ReflectOptions::default()).await?;
    for (name, city) in [("Ada", "London"), ("Grace", "New York")] {
        let email = format!("{}@example.com", name.to_lowercase());
        let row = json!({"name": name, "email": email, "city": city});
        customers.insert(row.as_object().unwrap(), tables.pool()).await?;
    }
    customers.objects().order_by_asc("name").fetch(tables.pool()).await
}
```

Everything else you can do with rows is in [Runtime models](runtime-models.md#query-and-write): filters, totals, updates
and deletes.

**Is your value a text from a form?** `value_from_text` turns it into the right type for the column, and
refuses `"abc"` for a number. For a whole file see [Import a CSV](#import-a-csv).

```rust
use rustango_dynmodels::{DynModel, DynModelError};
use serde_json::{Map, Value};

/// A sent form as a row. `names` holds the column names.
pub fn form_row(
    model: &DynModel,
    names: &[&str],
    texts: &[&str],
) -> Result<Map<String, Value>, DynModelError> {
    let cells = names.iter().zip(texts);
    cells
        .map(|(column, text)| Ok(((*column).to_owned(), model.value_from_text(column, text)?)))
        .collect()
}
```

**What happens when you press Create?**

```text
  You: create(spec)
        |
        v
  1. Check the spec                 a bad name, no key, a type that does not fit?
        |                           -> an error in plain words, the database is not touched
        v
  2. Take the lock                  a migration or another change is running?
        |                           -> Busy, try again
        v
  3. Look at the database           is the name taken? is the limit reached?
        |                           -> Exists, or Limit
        v
  4. Write "pending" in dyn_table   now a crash cannot be missed
        |
        v
  5. Make the table                 with its relations, indexes and rules
        |
        v
  6. Read it back and compare       is the table really what you asked for?
        |
        v
  7. Write "ready" and the history  only now the table is served
```

On PostgreSQL and SQLite steps 4 to 7 happen together, or not at all.

## Link two tables

An order belongs to a customer. So the table of orders has a column that points to a customer: a **relation**. You also
say what happens to the orders when the customer is deleted:

| `DynOnDelete` | When the customer is deleted |
|---|---|
| `Restrict` | It is refused while there are orders. |
| `Cascade` | The orders are deleted too. |
| `SetNull` | The orders stay, and their customer is empty. The column must be `nullable()`. |

```rust
use rustango_dynmodels::{DynColumn, DynIdent, DynModelError, DynModelSpec};
use rustango_dynmodels::{DynOnDelete, DynTable, DynType, TableEditor};

pub async fn make_orders(tables: &TableEditor) -> Result<DynTable, DynModelError> {
    // The type of the column is the type of the other table's key.
    let customer = DynColumn::new(DynIdent::column("customer_id")?, DynType::I64)
        .references(DynIdent::new("ud_customers")?, DynOnDelete::Restrict);
    let status = DynColumn::new(DynIdent::column("status")?, DynType::String)
        .max_length(10)
        .choices(vec!["open".to_owned(), "paid".to_owned()])
        .default("open");
    let total = DynColumn::new(DynIdent::column("total")?, DynType::Decimal).decimal(12, 2);
    let id = DynColumn::id(DynIdent::column("id")?);
    let spec = DynModelSpec::new(
        DynIdent::new("ud_orders")?,
        vec![id, customer, status, total],
    );
    tables.create(&spec, "Orders").await
}
```

The database guards the relation. An order for a customer who does not exist is refused.

**Only an e-mail address?** `.validator("email")` lets nothing else in. It is the check that your own
[models](models.md) use, so it has the same names: `email`, `url`, `slug`, `phone_e164`, `hex_color`, `iso_date` and
more. A wrong name is refused, and the error lists all of them.

**One to one?** Add `.unique()` to the column. Then each customer has at most one row there, such as one address card.

A relation points only to another table made this way, not to one of your models.

## Many to many

An order has many products, and a product is in many orders. This needs a third table with one row for each pair. One call
makes it:

```rust
use rustango_dynmodels::{DynColumn, DynIdent, DynModelError, DynModelSpec, DynType, TableEditor};

pub async fn link_products(tables: &TableEditor) -> Result<(), DynModelError> {
    let products = DynIdent::new("ud_products")?;
    let name = DynColumn::new(DynIdent::column("name")?, DynType::String).max_length(100);
    let id = DynColumn::id(DynIdent::column("id")?);
    tables.create(&DynModelSpec::new(products.clone(), vec![id, name]), "Products").await?;

    let link = DynIdent::new("ud_order_products")?;
    tables.create_link(&link, &DynIdent::new("ud_orders")?, &products).await?;
    Ok(())
}
```

The link table has the columns `id`, `orders_id` and `products_id`. It is a normal table: you may add a column, such as
the quantity. The same pair cannot be there twice, and a link goes away when its order or its product does.

## Indexes and rules

An **index** is like the index of a book: the database finds rows without reading every page. Add one for the columns
you filter by. A **check** is a rule that every row must follow. The database tests it, whoever writes the row.

```rust
use rustango_dynmodels::{DynCheck, DynExpr, DynIdent, DynIndex};
use rustango_dynmodels::{DynModelError, DynOp, DynTable, TableEditor};

pub async fn faster_and_safer(tables: &TableEditor) -> Result<DynTable, DynModelError> {
    let orders = DynIdent::new("ud_orders")?;
    let by_status = DynIndex::new(
        DynIdent::new("ud_orders_status")?,
        vec![DynIdent::column("status")?, DynIdent::column("customer_id")?],
    );
    tables.add_index(&orders, by_status).await?;

    // No order below zero. Take the spec, change it, give both to `apply`.
    let old = tables.get("ud_orders").await?.table_spec()?;
    let total = DynExpr::column(DynIdent::column("total")?);
    let not_negative = total.compare(DynOp::Gte, DynExpr::value(0_i64));
    let new = old.clone().check(DynCheck::new(DynIdent::new("ud_orders_total")?, not_negative));
    tables.apply(&old, &new, rustango_dynmodels::DataLoss::Refuse).await
}
```

An index can also be `unique()`. PostgreSQL has more: `method(DynIndexMethod::Gin)` for JSON columns, `Hash`, `Brin`, and
`include(..)`. `only(condition)` builds an index over a part of the rows, on PostgreSQL and SQLite.

Does a row break a rule? Then the admin and the REST API say which one, by its name and formula. They say nothing of a
rule over a secret column.

## Calculate

<!-- screenshot: the formula field with its live result type, light and dark -->

The price and the quantity are there. Who multiplies them? You could, in every report, and one day somebody forgets. A
**calculated column** does it for you. You give a formula, and the database keeps the result up to date. Nobody can write
a wrong total into it.

A person types the formula as text, and `DynExpr::parse` reads it:

```rust
use rustango_dynmodels::{DynColumn, DynExpr, DynIdent, DynModelError, DynModelSpec};
use rustango_dynmodels::{DynRow, DynTable, DynType, ReflectOptions, TableEditor};
use serde_json::json;

pub async fn make_lines(tables: &TableEditor) -> Result<DynTable, DynModelError> {
    let price = DynColumn::new(DynIdent::column("price")?, DynType::Decimal).decimal(10, 2);
    let columns = vec![
        DynColumn::id(DynIdent::column("id")?),
        DynColumn::new(DynIdent::column("product")?, DynType::String).max_length(40),
        price,
        DynColumn::new(DynIdent::column("qty")?, DynType::I32),
        DynColumn::new(DynIdent::column("sold_at")?, DynType::DateTime).default_now(),
    ];
    let spec = DynModelSpec::new(DynIdent::new("ud_lines")?, columns)
        .calculated(DynIdent::column("total")?, DynExpr::parse("price * qty")?)?
        .calculated(DynIdent::column("month")?, DynExpr::parse("start_of_month(sold_at)")?)?;
    tables.create(&spec, "Order lines").await
}

pub async fn sell_tea(tables: &TableEditor) -> Result<DynRow, DynModelError> {
    let lines = tables.model("ud_lines", ReflectOptions::default()).await?;
    let row = json!({"product": "tea", "price": "2.50", "qty": 4});
    // The answer holds `total`, 10.00. Nobody sent it.
    lines.insert(row.as_object().unwrap(), tables.pool()).await
}
```

You do not choose the type of the column. The formula knows it: `price * qty` is a decimal, `start_of_month` is a date.
`formula.result(&spec)` tells you before you save, so a form can show it while the user types.

The table is already there, with rows in it? `set_formula` adds the column and fills it in for every row. Call it again to
change the formula:

```rust
use rustango_dynmodels::{DynExpr, DynIdent, DynModelError, DynTable, TableEditor};

pub async fn size_of_a_sale(tables: &TableEditor) -> Result<DynTable, DynModelError> {
    let lines = DynIdent::new("ud_lines")?;
    let formula = DynExpr::parse("if(price * qty >= 100, 'big', qty > 10, 'many', 'small')")?;
    tables.set_formula(&lines, &DynIdent::column("size")?, formula).await
}
```

**What you can write in a formula:**

| You write | You get |
|---|---|
| `price`, `` `order` `` | A column. Use backticks when its name is a word of the formula language, such as `null` or `if`. |
| `5`, `1.20`, `'tea'`, `true` | A plain value. A quote inside a text is doubled: `'it''s'`. |
| `date('2026-01-31')`, `datetime('2026-01-31T10:00:00Z')` | A plain date, or a date and time. |
| `+ - *` and brackets | Numbers, as in school. |
| `a / b` | A decimal with 10 places. Empty when `b` is 0. |
| `a % b` | What is left of a division of whole numbers. |
| `round(a, 2)`, `abs(a)` | A rounded number, a number without its minus. |
| `ceil(a)`, `floor(a)` | The next whole number up, or down. `floor(-1.2)` is -2. |
| `greatest(a, b, ..)`, `least(a, b, ..)` | The largest or the smallest of numbers, dates or times. Empty when one of them is empty. |
| `length(a)` | How many characters a text has. `length('漢字')` is 2. |
| `concat(a, b, ..)` | Texts and whole numbers in one text. |
| `upper(a)`, `lower(a)`, `trim(a)`, `replace(a, 'x', 'y')`, `substr(a, 1, 3)`, `text(a)` | Text. `substr` counts from 1, and `text` turns a whole number into text. |
| `year(d)`, `quarter(d)`, `month(d)`, `week(d)`, `weekday(d)`, `day(d)`, `hour(t)`, `minute(t)` | A number. Sunday is 0, and weeks are the ISO weeks. |
| `date(t)`, `start_of_week(d)`, `start_of_month(d)`, `start_of_quarter(d)`, `start_of_year(d)` | A date. A week starts on Monday. One `start_of…` cannot stand inside another. |
| `coalesce(a, b, ..)` | The first one that is not empty. |
| `nullif(a, b)` | Empty when both are the same, else `a`. |
| `if(question, a, b)` | `a` when the answer is yes, else `b`. More questions go before the `b`: `if(q1, a, q2, b, c)`. |

A question compares with `=`, `<>`, `<`, `<=`, `>` and `>=`, asks `is null` or `is not null`, and joins with `and`, `or`
and `not`. `DynCondition::parse` reads one for a check or an index: `price > 0 and qty > 0`.

**A mistake gets a clear answer.** `price * ` says "expected a column or a value, found the end", with the place in the
text. `name + 1` says "it calculates with text: join texts with `concat(a, b)`".

**Good to know:**

- The text never goes to the database. It becomes data first, and the ORM writes the SQL. `price; drop table x` is only a
  formula that does not read.
- There is no "now". A calculated column is stored, so a "now" in it would be the moment of the last write.
- **Empty stays empty.** `price * qty` is empty when one of them is. Write `coalesce(qty, 0)` if you want a zero.
- All dates are in UTC. A sale at half past midnight in Paris belongs to the day before.
- A formula reads the plain columns of its own row. It cannot read another calculated column, the key that the database
  counts, or a secret.
- A rename goes into the formula. When you change the type of a column it reads, `change_column` gives the calculated
  column its new type. With `apply` you call `recalculate()` on the new spec yourself.
- A decimal keeps at most 28 digits, 12 of them after the point. A result that does not fit refuses the row.
- You may filter, sort and total by a calculated column, and give it an index. For "no two rows alike" use a unique
  index, as `unique()` is for plain columns.

### Give a formula a name

<!-- screenshot: the page of named formulas, light and dark -->

Three reports calculate the margin, and each one a little differently. Soon nobody trusts any of them. Write the formula
**once** and give it a name, like a recipe card in a kitchen. Then every column, rule, view and summary table calls it:

```rust
use rustango_dynmodels::{DynArg, DynExpr, DynFormula, DynIdent};
use rustango_dynmodels::{DynModelError, TableEditor};

pub async fn name_the_margin(tables: &TableEditor) -> Result<(), DynModelError> {
    let args = vec![
        DynArg::decimal(DynIdent::new("price")?, 10, 2),
        DynArg::decimal(DynIdent::new("cost")?, 10, 2),
    ];
    let margin = DynFormula::new(DynIdent::new("margin")?, args, DynExpr::parse("price - cost")?)?;
    tables.create_function(&margin, "Margin of one piece").await?;

    // `functions` knows the names, so parse with it.
    let formula = tables.functions().await?.parse("margin(price, 1.20) * qty")?;
    let (lines, gain) = (DynIdent::new("ud_lines")?, DynIdent::column("gain")?);
    tables.set_formula(&lines, &gain, formula).await?;
    Ok(())
}
```

- An **argument** has a name and a type. `margin(1, 2)` puts 1 where the formula says `price`, and 2 where it says `cost`.
- A formula can call another one. `parse_condition` reads a rule or a filter that calls them.
- `change_function` changes the formula **everywhere**: calculated columns are filled in again, views and rules are made
  again. Large tables take their time.
- It looks first, and a "no" changes nothing. It asks: Do all types still fit? Does some row break a rule then? Are there
  enough changes left for today? (It needs one for the formula and one for each table that changes.) Did somebody change a
  table outside of the editor? Does a view of another tool read the column?
- If the database still stops it half way, for example because two rows are equal under a unique index then, call it again
  with the same formula and it goes on. Or give it the old formula, and all is as before.
- A summary table shows the new numbers after its next `refresh`. Only when the formula gives another type, say 3 places
  after the point and not 2, is the table made new. Then it is refreshed at once. If just that refresh fails, you get its
  error, and the summary table is empty until you call `refresh`.
- `drop_function` gives `StillUsed` while something calls it. `function_history` tells who changed what.
- On PostgreSQL there is also a real function with your prefix, `ud_margin(price, cost)`, for your other tools. The other
  databases cannot call a function in a calculated column, so rustango writes the formula itself into each place there.
  A new formula with the same arguments and the same type of result goes into the same function: the views and rights of
  your other tools stay. With other types it is a new function, and PostgreSQL says no while a view of another tool calls
  the old one.
- A decimal argument rounds what it gets to its places. A formula has at most 10 arguments and uses each of them, and one
  tenant has at most 200 formulas.

## Let the database write by itself

Two small jobs are easy to forget in code: "note when this row was last changed" and "keep what was there before". The
database can do both at **every** write, no matter who writes: your app, an import, or a person with an SQL program. The
word for such a thing is a **trigger**: a doorbell that rings by itself when somebody opens the door. rustango has two of
them ready. You write no SQL.

<!-- screenshot: the two switches on the page of a table, light and dark -->

### The time of the last change

Name a date-and-time column, and the database puts the time in at each insert and update. Here a new column `changed_at`
is added first:

```rust
use rustango_dynmodels::{DynColumn, DynIdent, DynModelError, DynType, TableEditor};

pub async fn note_the_time(tables: &TableEditor) -> Result<(), DynModelError> {
    let (lines, column) = (DynIdent::new("ud_lines")?, DynIdent::column("changed_at")?);
    let changed_at = DynColumn::new(column.clone(), DynType::DateTime).nullable();
    tables.add_column(&lines, changed_at).await?;
    tables.set_touched(&lines, Some(&column)).await?;
    Ok(())
}
```

- The column can be empty, or starts as now. Rows from before stay empty until their next change.
- Nobody writes to it any more, also not a form or REST. The answer to an insert on SQLite does not hold the time yet:
  read the row again.
- `set_touched(&lines, None)` ends it. For a new table write `.touched(column)` on the spec.

### Keep old versions of a row

"What did this cost in March?" The table only knows today's price. So let the database copy each row to a second table
just before it changes or goes, like a drawer for old price tags:

```rust
use rustango_dynmodels::{DynIdent, DynModelError, DynRow, ReflectOptions, TableEditor};

pub async fn keep_old_lines(tables: &TableEditor) -> Result<(), DynModelError> {
    // From now on old rows go to `ud_lines_old`.
    tables.keep_old_rows(&DynIdent::new("ud_lines")?).await?;
    Ok(())
}

/// How the line `id` looked at each time before, the newest first.
pub async fn versions(tables: &TableEditor, id: i64) -> Result<Vec<DynRow>, DynModelError> {
    let old = tables.model("ud_lines_old", ReflectOptions::default()).await?;
    let rows = old.objects().filter("id", id).order_by_desc("old_id").limit(20);
    rows.fetch(tables.pool()).await
}
```

`ud_lines_old` has all columns of `ud_lines` and three of its own:

| Column | What it holds |
|---|---|
| `old_id` | A number that counts up. |
| `old_at` | When the row stopped being like this. |
| `old_what` | `update` or `delete`. |

**How it was at some moment?** The first old row with `old_at` after that moment. No such row? Then it is the row in the
table itself, if it was there already.

- One update of a thousand rows keeps a thousand old rows, and nobody empties the drawer for you. Call
  `forget_old_rows(&old, before)` with the name `ud_lines_old` and a time, for example in a nightly job: older rows go.
- Else it is only to read, and it has **its own rights**: `ud_lines_old.view`. Think before you give them. An old row still
  has the address that a customer asked you to change. A filter that hides some rows of `ud_lines` from a person does not
  know `ud_lines_old`. Secret columns are secret there too. But an option of
  your app that hides a column by its name does not know the first name of a renamed one: mark such a column
  [`secret()`](runtime-models.md) in the spec instead.
- Change the table as you like. A new column is added there first. A dropped column stays there with its old values. A
  renamed column keeps its first name there. If a new column needs a name that is taken, it gets `name_2`, also when you
  drop a column and add it again. The spec of `ud_lines` says where each one goes, in `old_rows`.
- `ud_lines_old` holds 64 columns at most: its own three, those of `ud_lines`, and the dropped ones. When it is full, you
  cannot add a column to `ud_lines`. Then begin a new drawer: `stop_keeping`, `rename_table` for `ud_lines_old`, and
  `keep_old_rows` again.
- `stop_keeping` is a pause. The old rows stay, and `keep_old_rows` goes on with them. They also stay when you drop
  `ud_lines`. You can rename or drop `ud_lines_old` only in a pause or after that.
- You drop `ud_lines` and make a new table with the same name? Its rows count from 1 again, so old and new would be mixed.
  `keep_old_rows` gives `Exists` then. Rename or drop the old `ud_lines_old` first.
- `old_at` and the time of the last change are the time of the write itself, also inside of a long transaction.
- A row with a [soft delete](#deleted-rows) is an `update`, because the row is still there.

**Another program writes to the table on PostgreSQL?** The copy is made with the rights of the login that writes. A login of
your own for another tool so needs the right to add old rows too, or its updates and deletes fail:

```sql
GRANT INSERT ON ud_lines_old TO other_tool;
GRANT USAGE ON SEQUENCE ud_lines_old_old_id_seq TO other_tool;
```

It cannot read the old rows with this. The logins that rustango makes for a tenant have all they need.

**Good to know about both:**

- The name of the table has at most 50 letters.
- `check` finds a trigger that somebody dropped or switched off. The next change of the table makes it again, and so does
  a second `keep_old_rows`.
- PostgreSQL and SQLite change a table and its triggers in one step. **MySQL and MariaDB** take the triggers away while
  the table changes. What others write in these moments is not kept. If a change stops there, call
  [`resume` or `undo`](#a-half-done-change).
- MySQL and MariaDB run no trigger when a delete in **another** table deletes or empties this row. So `keep_old_rows`
  refuses a table with a `Cascade` or `SetNull` relation there. Use `Restrict`.
- MySQL may forbid triggers to a login without the right `SUPER` while its binary log is on. You get `Ddl` with the two
  ways out, before anything changed.
- On SQLite a program that writes only the time column itself is not corrected.

## Join two tables

An order holds the number of its customer. A person wants the name. A **join** follows the relation and brings the
columns of the other table into the row:

```rust
use rustango_dynmodels::{DynModelError, DynRow, ReflectOptions, TableEditor};

pub async fn orders_with_names(tables: &TableEditor) -> Result<Vec<DynRow>, DynModelError> {
    let customers = tables.model("ud_customers", ReflectOptions::default()).await?;
    let orders = tables.model("ud_orders", ReflectOptions::default()).await?;
    orders
        .objects()
        .join("customer_id", &customers)
        // The relation is `customer_id`, so the customer is called `customer`.
        .columns(&["id", "total", "customer.name"])
        .filter("customer.email__contains", "@example.com")
        .order_by_asc("customer.name")
        .fetch(tables.pool())
        .await
}
```

Each row has the keys `id`, `total` and `customer.name`.

- **`join` or `left_join`?** `join` leaves out an order without a customer. `left_join` keeps it, and its
  `customer.name` is empty.
- **The name of the other table** is the relation's column without `_id`. A relation in a column `shop` is `shop.name`.
- **One more step?** Join from the joined table: `.join("customer.region_id", &regions)`, then `customer.region.name`. A
  query takes 5 joins.
- **`columns`** picks what you read. Without it a row has the columns of the first table only, as always.
- A deleted row of a table with soft delete is not joined. A secret column is neither read nor searched.
- You can join only along a relation, and only tables of one database.

A row has one customer, but a customer has many orders. So start from the table with the relation, the orders.

## Save a question as a view

The top ten customers again, for the third time this week. Save the question. A **view** is a saved question that looks
like a table: you read it, filter it and give it a REST address. It holds no rows of its own. The database asks the
question anew each time, so the answer is never old.

In the admin people [do this in a form](#ask-a-question-and-save-it). Here is the same in code.

A picture: a view is a window. What you see through it is the garden as it is now.

```rust
use rustango_dynmodels::{DynExpr, DynIdent, DynJoin, DynModelError, DynQuerySpec, DynTotal};

/// What each customer spent, the most first.
pub fn spent_by_customer() -> Result<DynQuerySpec, DynModelError> {
    let customer = DynJoin::new(
        DynIdent::new("customer")?,       // what the formulas call it
        DynIdent::column("customer_id")?, // the relation to follow
        DynIdent::new("ud_customers")?,
    );
    Ok(DynQuerySpec::new(DynIdent::new("ud_orders")?)
        .join(customer)
        .show(DynIdent::column("name")?, DynExpr::parse("customer.name")?)
        .count(DynIdent::column("orders")?)
        .total(DynIdent::column("spent")?, DynTotal::Sum, DynExpr::parse("total")?)
        .order_by(DynIdent::column("spent")?, true))
}
```

Look at the answer first, then save it:

```rust
use rustango_dynmodels::{DynIdent, DynModelError, DynPreview, DynQuerySpec, DynReader, DynTable};
use rustango_dynmodels::TableEditor;

/// The columns and the first 20 rows. Nothing is saved.
pub async fn look(tables: &TableEditor, q: &DynQuerySpec) -> Result<DynPreview, DynModelError> {
    tables.preview(q, &DynReader::app()).await
}

pub async fn save(tables: &TableEditor, q: &DynQuerySpec) -> Result<DynTable, DynModelError> {
    let name = DynIdent::new("ud_best_customers")?;
    tables.create_view(&name, q, "Best customers", &DynReader::app()).await
}
```

`DynReader::app()` says: this question comes from the app itself. Does it come from a person? Then read
[Who may ask, who may read](#who-may-ask-who-may-read) first.

**The parts of a question:**

| Part | What it does |
|---|---|
| `new(table)` | The table it starts from. |
| `join(DynJoin::new(name, column, table))` | Follows a relation. `.left()` keeps the rows without one, `.through(name)` goes on from another join. |
| `show(name, formula)` | One column of the answer: a column, `customer.city`, or any [formula](#calculate). |
| `total(name, what, formula)`, `count(name)` | One number for a group: `Count`, `CountDistinct`, `Sum`, `Avg`, `Min` or `Max`. The columns of `show` are then the groups. |
| `only(question)` | Which rows count: `total > 10 and customer.city = 'Rome'`. |
| `having(question)` | Which groups stay. It asks by the names in the answer: `spent > 100`. |
| `order_by(name, true)`, `limit(10)` | The largest first, and only ten. A limit needs an order, or it would pick any ten. |
| `with_deleted()` | Deleted rows count too, see [below](#deleted-rows). On a `DynJoin` it is for the joined table. |

The whole question is data, a `DynQuerySpec`. A form can send it as JSON, and the ORM writes the SQL.

**Good to know:**

- A view is only to read. A write answers `ReadOnly`.
- A question shows 50 columns at most.
- **Groups of text follow the database.** On MySQL and MariaDB the usual sorting rules do not see capital letters and
  accents: `Rome`, `rome` and `Rómé` are one group there, and one value for `CountDistinct`. PostgreSQL and SQLite make
  three. Do you want one group everywhere? Show `lower(city)`; it does not change accents. The rules are those of the
  database your tables are in.
- A secret column cannot be shown, and no filter may ask about it.
- A view reads tables, not other views. A view may read a summary table.
- For a REST address a view needs a key: show the `id` of its own table, without totals. Without one your code can read
  it, and REST answers 404. A summary table always has a key.

### Deleted rows

Many tables do not really delete a row. They write the time of the delete into a column, and all reads leave that row out.
This is a **soft delete**: the row is in the bin, not in the fire. Say in the spec which column it is:

```rust
use rustango_dynmodels::{DataLoss, DynColumn, DynIdent, DynModelError, DynTable, DynType, TableEditor};

pub async fn use_a_bin(tables: &TableEditor) -> Result<DynTable, DynModelError> {
    let gone = DynIdent::column("deleted_at")?;
    let old = tables.get("ud_orders").await?.table_spec()?;
    let mut new = old.clone().soft_delete(gone.clone());
    new.columns.push(DynColumn::new(gone, DynType::DateTime).nullable());
    tables.apply(&old, &new, DataLoss::Refuse).await
}
```

From now on `delete` only fills `deleted_at`. The rows are gone for every read: your code, the REST API, previews, views
and the refresh of a summary table. The views of the table change at once, a summary table with its next refresh.

- In your code, `restore` takes a row out of the bin, `force_delete` deletes it for good, and
  `objects().only_trashed()` shows what is in there: see [the trash](runtime-models.md#the-trash).
- A deleted row of a joined table counts as not there. With `.left()` you keep the order, without the name of its customer.
- Do you need them? `DynQuerySpec::with_deleted()` counts the deleted rows of the first table, and
  `DynJoin::with_deleted()` those of a joined one. "The customer is deleted, but show the name on the old order" is
  the second one.
- `ReflectOptions::soft_delete` in your code does not reach a view: the database knows nothing of it. For a table with
  views put the column in the spec.

### Who may ask, who may read

There are two rights, and they are easy to mix up:

- **Who may read the answer?** Whoever has the right to the view, such as `ud_best_customers.view`. They need no right to
  the tables behind it. That is useful: show the total of the salaries, and not one salary.
- **Who may ask the question?** Only a person who may read all of it. Otherwise Bo writes a view over the salaries,
  gives himself the right to *his* view, and knows them all.

So `preview`, `create_view`, `create_summary` and `change_query` want a `DynReader`. It says what the one who asks may
read. For a person, build it from the tables they may see:

```rust
use rustango::sql::Pool;
use rustango_dynmodels::{DynModelError, DynQuerySpec, DynReader, DynSpecs};

/// `may` tells if the person has a permission; `api` is what your REST API serves.
pub async fn reader_for(
    query: &DynQuerySpec,
    api: &DynSpecs,
    may: impl Fn(&str) -> bool,
    pool: &Pool,
) -> Result<DynReader, DynModelError> {
    let mut reader = DynReader::person();
    for table in query.tables() {
        if may(&format!("{table}.view")) {
            if let Some(view) = api.served(table.as_str(), pool).await? {
                reader = reader.may_view(&view);
            }
        }
    }
    Ok(reader)
}
```

- A table you did not name, or a column your API hides with `secret` or `skip`, gives `Forbidden`. Its text can be shown.
- Does your API show each person other rows, with `owned_by` or a filter? Then no person can ask over that table: a view
  would show the rows of everyone.
- Deleted rows need `.may_view_deleted()` too.
- `DynReader::app()` may read everything but secret columns. Use it for questions you wrote yourself, never for one that
  came from a form.
- The right is checked when the question is given. A view does not close when its maker loses a right; drop it, or take
  away the right to the view.

## Keep the answer in a summary table

A view asks each time. With a million orders that takes a while, and a page with ten numbers asks ten times. A **summary
table** keeps the answer. Reading it is fast. The answer is as old as the last **refresh**.

A picture: the view is the window, the summary table is a photo. Quick to look at, and now and then you take a new one.

```rust
use rustango_dynmodels::{DynIdent, DynModelError, DynQuerySpec, DynReader, DynRefresh, TableEditor};

pub async fn keep(tables: &TableEditor, q: &DynQuerySpec) -> Result<DynRefresh, DynModelError> {
    let name = DynIdent::new("ud_spent")?;
    tables.create_summary(&name, q, "Spent by customer", &DynReader::app()).await?;
    // It is empty until the first refresh.
    tables.refresh(&name).await
}
```

The editor adds a key called `id`, so no column of your answer may have that name. The numbers of `id` change with each
refresh: do not keep them, and no relation can point to them. You may add an index with `add_index`, as on any table.

**View or summary table?**

| | View | Summary table |
|---|---|---|
| How old is the answer | never old | as old as the last refresh |
| Reading a large question | slow each time | fast |
| Takes space | no | yes |
| Good for | small tables, numbers of this minute | reports, a page with many numbers |

### Refresh it at night

`RefreshSummary` is a ready [job](jobs.md). It needs the feature `jobs` of the crate:

```toml
rustango-dynmodels = { version = "0.1", features = ["postgres", "tenancy", "tables", "jobs"] }
```

Register it on your queue. On a queue for tenants, each job fills the table of its own tenant:

```rust
use rustango::jobs::{JobError, JobRegistry, JobSink};
use rustango_dynmodels::RefreshSummary;

pub async fn refresh_later<Q: JobRegistry + JobSink>(queue: &Q) -> Result<(), JobError> {
    queue.register::<RefreshSummary>().await;
    queue.dispatch(&RefreshSummary::new("ud_spent")).await
}
```

In the admin people [choose the time themselves](#keep-the-answer-in-the-admin). For "each night at three" in code, add it
to the [schedules](schedules.md) of your app:

```text
Schedules::new()
    .task::<RefreshSummary>()
    .seed("nightly-spent", Schedule::cron("0 3 * * *"), &RefreshSummary::new("ud_spent"))
```

**What you can count on:**

- **Nobody sees a half-full table.** Readers get the old rows until all the new ones are there.
- **A refresh that fails changes nothing.** The old rows stay. `last_refresh(name)` has `finished_at`, the age of the
  rows, and `failed_at` with `error`, when the last try went wrong.
- **Two at once do not mix.** The second one waits for the first.
- **Twice is fine.** A job that is repeated after a crash gives the same rows.
- **Hidden stays hidden.** In an app with a `Console`, the job does not fill a table from a column that its options hide. The
  run fails with `HiddenColumn`.
- **It has an end.** After 10 minutes the database stops the refresh, and you get `TooSlow`. On SQLite after one, because
  nobody else can write meanwhile. It also stops when the server that asked for it is gone; only on MySQL it then runs to
  its end.
- **A change waits for it, but not long.** You change the summary table, or a table it reads, while it is refreshed? Then you
  get `Busy` after some seconds.

### When a table below changes

You rename `total` to `price` in `ud_orders`. The views and summary tables that read it follow, and so does a new name of
the whole table. You drop `total`? Then you get `StillUsed` with the names of those who need it. Change their question
first, or drop them.

```rust
use rustango_dynmodels::{DataLoss, DynExpr, DynIdent, DynModelError, DynQuerySpec, DynReader};
use rustango_dynmodels::TableEditor;

pub async fn change_the_view(tables: &TableEditor) -> Result<(), DynModelError> {
    let view = DynIdent::new("ud_best_customers")?;
    let orders = DynIdent::new("ud_orders")?;
    let q = DynQuerySpec::new(orders).count(DynIdent::column("orders")?);
    tables.change_query(&view, &q, &DynReader::app()).await?;
    // It holds no rows, so there is nothing to lose.
    tables.drop_table(&view, DataLoss::Refuse).await?;
    Ok(())
}
```

A summary table that gets a question with other columns is empty until its next refresh. With the same columns it keeps
the old rows until then.

## Recipes

### The top ten

Which customers bought the most? Group the orders by the customer, add up, and take the first ten:

```rust
use rustango_dynmodels::{aggregates, DynModelError, ReflectOptions, TableEditor};
use rustango::core::SqlValue;
use std::collections::HashMap;

pub async fn top_ten(
    tables: &TableEditor,
) -> Result<Vec<HashMap<String, SqlValue>>, DynModelError> {
    let customers = tables.model("ud_customers", ReflectOptions::default()).await?;
    let orders = tables.model("ud_orders", ReflectOptions::default()).await?;
    orders
        .objects()
        .join("customer_id", &customers)
        .values(&["customer_id", "customer.name"])
        .annotate("spent", aggregates::sum("total"))
        // `true` is "the largest first". The number decides between equals.
        .order_by(&[("spent", true), ("customer_id", false)])
        .limit(10)
        .fetch(tables.pool())
        .await
}
```

Group by the number too, not only by the name. There may be two customers called Ada.

### Find duplicates

Somebody typed the same product twice. Group by the column that should be different in every row, and keep the groups
with more than one:

```rust
use rustango_dynmodels::{aggregates, DynModel, DynModelError};
use rustango::core::{Op, SqlValue};
use rustango::sql::Pool;
use std::collections::HashMap;

pub async fn duplicates(
    model: &DynModel,
    column: &str,
    pool: &Pool,
) -> Result<Vec<HashMap<String, SqlValue>>, DynModelError> {
    model
        .objects()
        .values(&[column])
        .annotate("times", aggregates::count_all())
        .having("times", Op::Gt, 1_i64)
        .order_by(&[("times", true), (column, false)])
        .fetch(pool)
        .await
}
```

No rows? Then add a unique index, and it stays that way.

### Many rows at once

One call for a thousand rows is much faster than a thousand calls. `insert_many` writes all rows or none. `upsert_many`
looks at a key first: is the row there, it is updated; is it not, it is inserted:

```rust
use rustango_dynmodels::{DynModelError, ReflectOptions, TableEditor};
use serde_json::{json, Map, Value};

pub async fn names_by_email(tables: &TableEditor) -> Result<u64, DynModelError> {
    let customers = tables.model("ud_customers", ReflectOptions::default()).await?;
    let rows: Vec<Map<String, Value>> = [("Ada L.", "ada@example.com"), ("Alan", "alan@example.com")]
        .into_iter()
        .map(|(name, email)| json!({"name": name, "email": email}))
        .filter_map(|row| row.as_object().cloned())
        .collect();
    // `email` is unique, so it can tell who is who.
    customers.upsert_many(&rows, &["email"], tables.pool()).await
}
```

- The key is one unique column, or all columns of one unique index. Without one you get `NotUnique`.
- Only the columns you name are changed. The same key twice in one call? The last row wins.
- MySQL and MariaDB look at every unique index of the table, not only at yours. With a second one the editor refuses,
  because the database could change the wrong row.
- Does a [soft-deleted](runtime-models.md) row have the key? Then you get `Row` with `Deleted` inside. The row stays
  deleted and unchanged: bring it back first if you want it.
- One change for many rows: `objects().filter("status", "open").update(&patch, pool)`. It gives back how many rows
  matched. The new value can be a formula too, see [below](#take-three-from-stock).
- A wrong row gives `Row` with its number, and nothing is written. That is true for each reason: a text outside the
  `choices`, a text that is too long, a number with too many digits, a broken rule, a value that another row has. Row 1 is
  the first one.

Sometimes the list has old and new things in it, and the old ones must stay as they are. `insert_missing` puts in only the
new ones. And when every row gets its own new value, `update_many` finds each row by its `id`:

```rust
use rustango::sql::Pool;
use rustango_dynmodels::{DynModel, DynModelError};
use serde_json::{json, Map, Value};

/// `rows` in the form that the calls take.
fn maps(rows: Vec<Value>) -> Vec<Map<String, Value>> {
    rows.into_iter().filter_map(|row| row.as_object().cloned()).collect()
}

/// How many were new.
pub async fn add_the_new(customers: &DynModel, pool: &Pool) -> Result<u64, DynModelError> {
    let rows = vec![
        json!({"name": "Ada", "email": "ada@example.com"}),
        json!({"name": "Grace", "email": "grace@example.com"}),
    ];
    customers.insert_missing(&maps(rows), &["email"], pool).await
}

/// How many of them were found.
pub async fn new_names(customers: &DynModel, pool: &Pool) -> Result<u64, DynModelError> {
    let rows = vec![json!({"id": 1, "name": "Ada King"}), json!({"id": 2, "name": "Alan T."})];
    customers.update_many(&maps(rows), pool).await
}
```

- `insert_missing` does not touch a row that is there, not even its time of the last change. Two servers may run it with
  the same list at the same time: each row goes in once.
- `update_many` changes only the columns you name. A row that is not there is not counted, and a soft-deleted one is an
  error.
- Every one of these calls has a form with `_on` at the end: `insert_many_on(&rows, &mut tx)`. It works in a
  [transaction](transactions.md) that you opened. A wrong row takes back the rows of its own call, and your transaction
  goes on.

### Find it, or make it

"Give me the tag *red*. If there is none, make one." Easy: look, and insert when nothing is there. But two people can look
at the same moment, and then both insert. `get_or_create` is safe there: one of them makes the row, both get it.

```rust
use rustango::sql::Pool;
use rustango_dynmodels::{DynModel, DynModelError, DynRow};
use serde_json::json;

/// The customer, and `true` when it is a new one.
pub async fn customer(customers: &DynModel, email: &str, pool: &Pool) -> Result<(DynRow, bool), DynModelError> {
    let by = json!({"email": email});
    let defaults = json!({"name": "New customer"});
    let (by, defaults) = (by.as_object().unwrap(), defaults.as_object().unwrap());
    customers.get_or_create(by, defaults, pool).await
}

/// The same, but a customer who is there gets the new name.
pub async fn renamed(customers: &DynModel, email: &str, name: &str, pool: &Pool) -> Result<DynRow, DynModelError> {
    let (by, values) = (json!({"email": email}), json!({"name": name}));
    let (by, values) = (by.as_object().unwrap(), values.as_object().unwrap());
    let (row, _new) = customers.update_or_create(by, values, pool).await?;
    Ok(row)
}
```

- `by` names the key, or all columns of one unique index. Without one you get `NotUnique`: nothing would stop a second row.
- `defaults` are used only for a new row. Together with `by` they need every column that an insert needs.
- Is the row there but soft-deleted? Then you get `Deleted`, not a second one.
- `get_or_create_on` and `update_or_create_on` work in your open transaction.

### Take three from stock

Two people want the last pen at the same moment. If your code first reads the stock, then thinks, then writes, both see
"1 left" and both buy it. So let the database do it in **one statement**: "take 3 away, if there are at least 3".

```rust
use rustango::sql::Pool;
use rustango_dynmodels::{DynCondition, DynExpr, DynModel, DynModelError};

/// `true` when the shop had enough.
pub async fn take(goods: &DynModel, id: i64, n: i64, pool: &Pool) -> Result<bool, DynModelError> {
    let set = [
        ("stock", DynExpr::parse(&format!("stock - {n}"))?),
        ("sold", DynExpr::parse(&format!("sold + {n}"))?),
    ];
    let changed = goods
        .objects()
        .filter("id", id)
        .where_(DynCondition::parse(&format!("stock >= {n}"))?)
        .update(&set, pool)
        .await?;
    Ok(changed == 1)
}
```

The number you get back is the answer. `1`: the pens are yours. `0`: there were not enough, and nothing changed. The
database lets one buyer in after the other, like a shop with one till.

- `update` takes a JSON object of plain values, or a list of columns with a [formula](#calculate) for each.
- Every formula reads the row as it was before: `stock` in the second line is still the old number.
- The result must fit the column. A decimal is rounded to its places. For a whole number from a decimal use `floor` or
  `ceil`, for a text that can be too long `substr`. Else you get `InvalidSpec` and nothing is written. A number that is
  too large for its column is an error of the database, and nothing is written either.
- `where_` works in every query, also before `fetch` and `count`. It reads the columns of this table.
- Secret columns are not read and not set. A column with `choices` or a validator takes only a plain value.

Do you also write an order? Then the two must succeed or fail together. Inside [`atomic`](transactions.md) every call on
the same pool belongs to one transaction, runtime tables and your own models alike. With a transaction you opened
yourself, call `update_on(&set, &mut tx)`.

```rust
use rustango::sql::{atomic, Pool};
use rustango_dynmodels::{DynExpr, DynModel, DynModelError};
use serde_json::json;

/// `false` when no pen is left; then no order is written.
pub async fn buy_a_pen(goods: &DynModel, orders: &DynModel, pool: &Pool) -> Result<bool, DynModelError> {
    let (goods, orders, on) = (goods.clone(), orders.clone(), pool.clone());
    atomic(pool, move |_tx| {
        Box::pin(async move {
            let set = [("stock", DynExpr::parse("stock - 1")?)];
            let pens = goods.objects().filter("id", 1_i64).filter("stock__gte", 1_i64);
            if pens.update(&set, &on).await? == 0 {
                return Ok(false);
            }
            let order = json!({"goods_id": 1, "qty": 1});
            orders.insert(order.as_object().unwrap(), &on).await?;
            Ok(true)
        })
    })
    .await
}
```

## Import a CSV

A CSV file is a table as plain text: one row on a line, commas between the cells. Every spreadsheet can save one. The
first line holds the names of the columns.

**1. Is there no table yet?** Let the file say what it needs. The editor looks at the first 1000 rows and guesses the
type of each column:

```rust
use rustango_dynmodels::{CsvImport, DynColumn, DynIdent};
use rustango_dynmodels::{DynModelError, DynModelSpec, TableEditor};

pub async fn table_for(tables: &TableEditor, csv: &str) -> Result<(), DynModelError> {
    let mut columns = vec![DynColumn::id(DynIdent::column("id")?)];
    for column in CsvImport::new().columns(csv.as_bytes())? {
        // The person knows more than a guess: no two contacts share an address.
        columns.push(match column.name.as_str() {
            "email" => column.unique(),
            _ => column,
        });
    }
    let spec = DynModelSpec::new(DynIdent::new("ud_contacts")?, columns);
    tables.create(&spec, "Contacts").await?;
    Ok(())
}
```

`Full name` becomes the column `full_name`. A postcode such as `01234` stays a text, because a number would lose the
zero. A guess is only a guess, so show it to the person first.

**2. Look before you jump.** `preview` reads the first rows and checks them. It writes nothing:

```rust
use rustango_dynmodels::{CsvImport, DynModel, DynModelError};

pub fn look(model: &DynModel, csv: &str) -> Result<Vec<String>, DynModelError> {
    let preview = CsvImport::new().preview(model, csv.as_bytes(), 20)?;
    let problems = preview.problems.iter();
    Ok(problems.map(|p| format!("line {}: {}", p.line, p.why)).collect())
}
```

`preview.columns` tells which column takes which cells, and `preview.rows` holds the rows as texts, for a small table on
the page. The line numbers are those of the file. Your user opens it and looks at line 7.

**3. Import.** Give it the file itself. It is read piece by piece, so it does not need to fit in the memory:

```rust
use rustango::sql::Pool;
use rustango_dynmodels::{CsvImport, CsvReport, DynModel, DynModelError};
use std::fs::File;

pub async fn import_contacts(
    model: &DynModel,
    file: File,
    upload: i64,
    pool: &Pool,
) -> Result<CsvReport, DynModelError> {
    CsvImport::new()
        .column("Mail", "email")
        .skip("Notes")
        .update_by(&["email"])
        .keep_good_rows()
        .resume_as(format!("upload-{upload}"))
        .run(model, file, pool)
        .await
}
```

| Call | What it does | Without it |
|---|---|---|
| `column("Mail", "email")` | The cells under `Mail` go to the column `email`. | By name: `Full name` is `full_name` |
| `skip("Notes")` | Leaves these cells out. | A header without a column is an error |
| `update_by(&["email"])` | Updates the row with this key, inserts a new one. The key must be unique. | Always inserts |
| `keep_good_rows()` | Saves the good rows, and reports the wrong ones. | All rows or none: `NotImported` |
| `resume_as(name)` | Goes on after a crash, see below. | Starts again |
| `delimiter(b';')` | What is between two cells. | A comma |
| `max_bytes(n)`, `max_line(n)` | Refuses a larger file, a longer line. | 100 MB, 1 MB |

The report has `rows`, `saved`, `refused` and the first 100 `problems`.

- An **empty cell** is empty in the table too. If the column must have a value, it gets its default; without a default
  the row is wrong.
- Dates are `2026-12-31`, times `2026-12-31T10:00:00Z`, numbers `1234.50` without a comma for the thousands. A file
  with `31.12.2026` is refused, not guessed. Nobody likes a birthday on the wrong day.
- The file must be UTF-8 text. In a spreadsheet choose "CSV UTF-8".
- A cell may have more than one line. Its line ends are saved as `\n`, also when the file has `\r\n`.
- A quote that is never closed stops the import. Else half of the file would end up in one cell.
- Rows are written 500 at a time. Without `keep_good_rows` one transaction holds them all, so a very large file keeps
  it open for long.

**In a job.** A large file takes minutes, so let a [background job](jobs.md) do it. `run` is a plain function, and
it takes the `pool()` of the job. What if the server stops in the middle?

```text
  rows    1 …  500     saved, and "500 rows done" with them
  rows  501 … 1000     saved, and "1000 rows done" with them
  rows 1001 … 1500     the power goes off: nothing of this part is saved
        |
        v
  the job runs again   "upload-7? 1000 rows are done" -> goes on with row 1001
```

The rows and the note are saved in one transaction, so no row is there twice. This needs `resume_as` with a name that is
new for each file, such as the number of the upload. Another file under an old name is refused. The notes are in the
model `DynImport`; delete old ones when you like.

A job of a tenant with a schema of its own can fill tables, but not make them. So make the table in the request, and
import in the job.

## Export a CSV

Every query can become a file:

```rust
use rustango::sql::Pool;
use rustango_dynmodels::{CsvExport, DynModel, DynModelError};

pub async fn contacts_as_csv(model: &DynModel, pool: &Pool) -> Result<Vec<u8>, DynModelError> {
    let query = model.objects().columns(&["full_name", "email"]);
    let mut file = Vec::new();
    CsvExport::new().write(query, &mut file, pool).await?;
    Ok(file)
}
```

**Why is there a `'` in my file?** A spreadsheet runs a cell that starts with `=`, `+`, `-` or `@` as a formula. If a
stranger typed `=…` as their name, your accountant's computer would run it. So such a text gets a `'` in front, and it
stays a text. Numbers are left alone. Is the file for a program? Then `CsvExport::new().raw()` writes everything as it is.

Secret columns are left out. A query without an order and a limit is read in parts, so a large table does not fill the
memory. Any other query is read in one go.

Is a summary table refreshed while you write it to a file? Then `write` stops with `Refreshed`, so half a file never looks
like a whole one. Throw the file away and start again.

## Change a table safely

Tables change, and the rows in them should live through it. Each change has its own call:

| You want to | Call |
|---|---|
| Add a column | `add_column` |
| Give a column another type, length, default or choices | `change_column` |
| Drop a column | `drop_column` |
| Rename a column or a table | `rename_column`, `rename_table` |
| Add or drop an index | `add_index`, `drop_index` |
| Give a view or a summary table another question | `change_query` |
| Add a calculated column, or give it a new formula | `set_formula` |
| Make several changes in one go | `apply(&old, &new, ..)` |
| Look at the steps before you do them | `plan(&old, &new)` |
| Change the name for people | `set_label` |
| Drop the table | `drop_table` |

```rust
use rustango_dynmodels::{DataLoss, DynColumn, DynIdent, DynModelError, DynType, TableEditor};

pub async fn change_customers(tables: &TableEditor) -> Result<(), DynModelError> {
    let customers = DynIdent::new("ud_customers")?;

    // There are rows, so the new column needs a default, or must be `nullable()`.
    let points = DynColumn::new(DynIdent::column("points")?, DynType::I64).default(0_i64);
    tables.add_column(&customers, points).await?;

    // A rename keeps the data. Dropping and adding a column does not.
    let (city, town) = (DynIdent::column("city")?, DynIdent::column("town")?);
    tables.rename_column(&customers, &city, &town).await?;

    // This would delete data, so the editor asks: are you sure?
    let sure = tables.drop_column(&customers, &town, DataLoss::Refuse).await;
    assert!(matches!(sure, Err(DynModelError::WouldLoseData { .. })));

    // The user said yes.
    tables.drop_column(&customers, &town, DataLoss::Allow).await?;
    Ok(())
}
```

**Four things keep you safe:**

- **No silent loss.** A change that may lose data is refused until you pass `DataLoss::Allow`. Show the user the steps
  in the error, and pass it only after they agree.
- **No lost update.** `apply` takes the spec you read. Did a colleague change the table in the meantime? Then you get
  `Stale`, and their change stays.
- **Nothing in use disappears.** A table that another one points to, or that a view reads, is not dropped.
- **No surprise from outside.** Did somebody change the table by hand, with a database tool? Then you get `Drifted`, and
  the editor does not touch it. `check(name)` looks without changing anything.

**A rename is a small rebuild.** Indexes, rules and links that got their name from the table get the new name too, so
the old name is free for a new table. The database makes them again, which takes a while on a big table. A name that you
chose in code stays.

**Rights follow the table.** People hold rights such as `ud_customers.view`. Drop the table, and those rights are deleted
with it, in the same step. So a new table with the old name starts closed. Rename the table, and the rights get the new
name. Does your app keep rights in its own tables, with a [permission source](auth-backends.md)? The editor cannot delete
those. So it does not use a dropped name again, and you get `NameUsedBefore`.

After a change, call `tables.model(..)` again. An old model still has the old columns.

## Who changed what

Each finished change is one row in the history: who, when, the spec before and the spec after. The history of a table
stays when the table is dropped.

```rust
use rustango_dynmodels::{DynModelError, TableEditor};

pub async fn story(tables: &TableEditor) -> Result<Vec<String>, DynModelError> {
    let changes = tables.history("ud_customers", 20).await?; // the newest first
    Ok(changes.iter().map(|c| format!("{} at {}", c.who, c.at)).collect())
}
```

## Several tenants

Each tenant has its own tables, its own specs and its own history. Two tenants can both have a `ud_customers`, with
different columns, and never see each other's.

```rust
use axum::http::request::Parts;
use rustango_dynmodels::{DynModelError, TableEditor, TableRules};
use rustango::sql::Pool;

/// In a handler: the tables of the tenant the request is for.
pub async fn in_a_request(
    rules: &TableRules,
    parts: &Parts,
    user: &str,
) -> Result<TableEditor, axum::response::Response> {
    Ok(TableEditor::for_request(rules, parts).await?.by(user))
}

/// In a job: `pool` is the `pool()` of its `JobTenant`.
pub fn in_a_job(rules: &TableRules, pool: &Pool) -> Result<TableEditor, DynModelError> {
    Ok(TableEditor::new(rules, pool)?.by("nightly import"))
}
```

There is also `TableEditor::for_tenant(&rules, &pools, &org)`, for code that has the server's tenant pools.

A tenant that is a **schema** in a shared PostgreSQL database logs in with a login that may not change tables. In a
request the editor uses the right login for you. A job has only the tenant's own login, so there you get `NoTarget`:
a job can fill the tables of such a tenant, but not change them. A tenant with its own database has no such limit.

## A REST API for the tables

`DynTable` can feed a [`DynRouter`](runtime-models.md#rest-endpoints). Every table that is ready gets its endpoints, and a
new one is there within seconds:

```rust
use std::sync::Arc;

use rustango::tenancy::auth_backends::{ApiKeyBackend, AuthBackend, ModelBackend};
use rustango::tenancy::RouterAuthExt;
use rustango_dynmodels::{DynModelError, DynRouter, DynSpecs, DynTable};

pub fn warehouse_api() -> Result<axum::Router, DynModelError> {
    // Who is calling? A name and password, or an API key.
    let logins: Vec<Arc<dyn AuthBackend>> = vec![Arc::new(ModelBackend), Arc::new(ApiKeyBackend)];
    // GET /api/tables/ud_customers, with the permission `ud_customers.view`.
    let specs = DynSpecs::new::<DynTable>("ud_")?;
    Ok(DynRouter::new(specs).tenant_router("/api/tables").require_auth(logins))
}
```

A link is safe here too. Somebody may write orders but not see customers. Then they cannot put a new customer into an
order: each number gets the same answer, so nobody can find out which customers there are.

Deleting follows the links as well. A customer takes its orders along (`Cascade`)? Then the caller also needs
`ud_orders.delete`. With `SetNull` it is `ud_orders.change`. Without it the answer is 403 and nothing is deleted. The
admin asks for the same rights.

Who changed which row? Say `DynSpecs::new::<DynTable>("ud_")?.options(ReflectOptions::default().audit_all())`, and each
write over REST is in the [audit log](runtime-models.md#who-changed-what).

Do not forget `.require_auth(..)`. It finds out who is calling. Without it nobody is signed in, so every answer is a
refusal.

### While a table changes

Somebody adds a column while others read. What do the readers see? The table as it was, as long as the database still
has it like that. For the short moment in between they get a **503** with `Retry-After: 1`: "come back in a second".
They never get a 404, which would tell a browser or a search engine that the table is gone. The admin does the same.

On MySQL and MariaDB a change can stop [half way](#a-half-done-change). Then the 503 stays until you finish it.

In your own code, ask the error:

```rust
use rustango::sql::Pool;
use rustango_dynmodels::{DynModel, DynModelError, DynRow, DynSpecs, ReflectOptions};

pub async fn all_goods(specs: &DynSpecs, pool: &Pool) -> Result<Vec<DynRow>, DynModelError> {
    let Some((spec, _version)) = specs.load("ud_goods", pool).await? else {
        return Ok(Vec::new()); // There is no such table.
    };
    let goods = DynModel::from_spec(&spec, ReflectOptions::default(), pool).await?;
    match goods.objects().fetch(pool).await {
        // The table changed since `load`: load it again, or answer 503.
        Err(e) if e.table_changed() => Err(e),
        rows => rows,
    }
}
```

With `?` in a handler such an error becomes the 503 by itself. `table_changed()` is also `true` when a column got another
type meanwhile.

The other errors become the right answer too, the same one that `DynRouter` gives:

| What was wrong | Answer |
|---|---|
| A value outside the `choices`, too long, with too many digits, or refused by a validator | 422, with the field in `details` |
| A broken rule that is about one column | 422, with the field in `details` |
| A broken rule about two or more columns, or a link to a row that is not there | 400 |
| A value that must be unique and is taken, a soft-deleted key, or a delete of a row that others point to | 409 |
| The database is away, or two writes were in each other's way | 503 with `Retry-After` |

The words of the database are only in the log. For many rows the text starts with the number: `row 2: invalid input`.

## What went wrong

Every error is a `DynModelError` with its own name, so your code can tell them apart. Its text is made for people: you
can show it.

| Error | What it means | What to do |
|---|---|---|
| `InvalidSpec` | The spec cannot be a table. The text says which part: no columns, no key, two columns with one name, a default that does not fit. | Correct that part. Nothing was made. |
| `Formula` | The text of a formula does not read. `at` is the place of the first wrong letter. | Show the text with that place marked. |
| `InvalidName` | A name with a space, a capital letter in the prefix, a quote or another sign. | Use `a` to `z`, `0` to `9` and `_`. |
| `Prefix` | The table's name does not start with your prefix. | Call it `ud_orders`, not `orders`. |
| `Exists` | A table, view or index has this name. | Choose another name, or change the table that is there. |
| `NameUsedBefore` | A dropped table had this name, and your app's own permission source may still give rights to it. | Choose another name. |
| `Limit` | Too many tables, or too many changes in 24 hours. | Drop a table you do not need, wait, or raise the limit in `TableRules`. |
| `Busy` | A migration, another change, a refresh or a long query holds the table, or it changes right now. `table_changed()` is `true`. | Try again in a moment. |
| `TenantLimit` | One tenant changed its tables so often that its part of the server's memory is full. Its tables go on working as they are, and so do all other tenants. | Start the server again: that makes room. Then lower `max_changes_per_day` in `TableRules`. |
| `Forbidden` | The person may not read a table, a column or the deleted rows the question asks for. | Show the text. See [Who may ask](#who-may-ask-who-may-read). |
| `WouldLoseData` | The change drops or shortens data. `steps` says where. | Ask the user. Then call again with `DataLoss::Allow`. |
| `NameTaken` | A column cannot get this name: `by` uses it already. | Choose another name. |
| `Breaks` | The question of `by` would not work after this change. `why` says what is wrong. | Change that question first. |
| `StillUsed` | A table, a view, an index, a check or a formula uses it. `by` says which. | Change or drop those first. |
| `Stale` | Somebody changed the table after you read it. | Read it again, and look if your change still makes sense. |
| `Drifted` | Somebody changed the table outside of the editor. | Put it back by hand. The text says what differs. A formula comes back with `set_formula`, a trigger with `keep_old_rows` or any other change. |
| `HalfDone` | A change stopped in the middle. | `resume` or `undo`, see below. |
| `Ddl` | The database refused the change, for example a new `unique` column with equal rows. The text has its reason. | Correct the rows or the spec. |
| `NoTarget` | This login may not change tables. | See [Several tenants](#several-tenants). |
| `UnknownFormat` | A newer version of the crate wrote this row. | Update the app on this server. |
| `NotFound` | There is no such table. | Look at `list()`. |
| `Csv` | The file cannot be read, or a header has no column. `line` tells where. | Look at that line. Name a column, or `skip` it. |
| `NotImported` | Some rows of the file are wrong, so nothing was saved. | Show the `problems` of the report, or use `keep_good_rows`. |
| `Join` | A join follows no relation, or you named a column of a table that is not joined. | Look at the relations of the spec. |
| `NotUnique` | `upsert_many`, `insert_missing`, `get_or_create` or `update_or_create` cannot tell the rows apart by these columns. | Add a unique index, or use another key. |
| `Deleted` | The key is the one of a soft-deleted row. | Bring that row back with `restore`, or use another key. |
| `BrokenRule` | The values break a rule of the table. `columns` says which ones it is about. | Show the text: it has the rule in words. |
| `StillReferenced` | A delete of a row that rows of other tables point to. | Delete or change those rows first. |
| `MissingRule` | A spec of your own has a check that the real table does not have. Only the database can keep a check, so nothing would. | Add the check to the table, or take it out of the spec. |
| `ReadOnly` | A write to a view or a summary table. | Write to the tables it reads. |
| `HiddenColumn` | The question of a summary table reads a column that the app hides now. | Give it another question. |
| `Refreshed` | The summary table got new rows while you exported it. | Export it again. |
| `TooSlow` | A preview took more than 10 seconds, or a refresh too many minutes. | Ask for fewer rows with `only`, or add an index. |
| `Row` | One of many rows is wrong. `row` is its number, from 1. | Correct it and send all again. Nothing was written. |

### A half-done change

MySQL and MariaDB save each step at once. Pull the plug between two steps, and one of them is done and the other is not.
The editor wrote down what it wanted to do, so it can go on:

```rust
use rustango_dynmodels::{DynIdent, DynModelError, DynState, TableEditor};

pub async fn finish_all(tables: &TableEditor) -> Result<(), DynModelError> {
    for table in tables.list().await? {
        if table.state == DynState::Pending {
            // Or `undo`, to go back. A dropped column comes back empty.
            tables.resume(&DynIdent::new(table.name)?).await?;
        }
    }
    Ok(())
}
```

Both look at the real table first and do only the steps that are missing. You can call them twice.

## Types in each database

| `DynType` | In JSON | PostgreSQL | MySQL, MariaDB | SQLite |
|---|---|---|---|---|
| `I16`, `I32`, `I64` | `i16`, `i32`, `i64` | `SMALLINT`, `INTEGER`, `BIGINT` | `SMALLINT`, `INT`, `BIGINT` | `INTEGER` |
| `F32`, `F64` | `f32`, `f64` | `REAL`, `DOUBLE PRECISION` | `FLOAT`, `DOUBLE` | `REAL` |
| `Decimal` | `decimal` | `NUMERIC(12, 2)` | `DECIMAL(12, 2)` | `NUMERIC` |
| `Bool` | `bool` | `BOOLEAN` | `TINYINT(1)` | `INTEGER` |
| `String` with a length | `string` | `VARCHAR(100)` | `VARCHAR(100)` | `TEXT` |
| `String` without one | `string` | `TEXT` | `LONGTEXT` | `TEXT` |
| `Date`, `Time` | `date`, `time` | `DATE`, `TIME` | `DATE`, `TIME(6)` | `TEXT` |
| `DateTime` | `date_time` | `TIMESTAMPTZ` | `DATETIME(6)` | `TEXT` |
| `Uuid` | `uuid` | `UUID` | `CHAR(36)` | `TEXT` |
| `Json` | `json` | `JSONB` | `JSON` | `TEXT` |
| `Binary` | `binary` | `BYTEA` | `LONGBLOB` | `BLOB` |

**Money?** Take `Decimal`. A `F64` turns 0.10 + 0.20 into 0.30000000000000004, and your accountant will call you.

SQLite does not know the length of a text. The editor's own models still check it, because they read the spec. A model
from `DynModel::reflect` sees only the database, so there the length is not checked on SQLite.

What each database cannot do:

| | PostgreSQL | MySQL, MariaDB | SQLite |
|---|---|---|---|
| Whole change or nothing | yes | step by step, with `resume` and `undo` | yes |
| An index over a part of the rows (`only`) | yes | no | yes |
| `Gin`, `Hash`, `Brin`, `include` | yes | no | no |
| A backslash in a default or a rule | yes | no | yes |
| A UUID as the key | yes | yes | no |
| `upper` and `lower` of `é` | yes | yes | only `a` to `z` |
| A formula over a relation with `Cascade` or `SetNull` | yes | no | yes |
| A backslash in a formula | yes | no | yes |

## Limits

- One table has at most 50 columns, 20 indexes and 20 checks. Names have at most 63 letters. A table of old rows has at
  most 64 columns, with the dropped ones.
- One tenant has at most 200 tables and makes at most 500 changes in 24 hours. `TableRules` changes both.
- Every new shape of a table takes a little memory in each server until it restarts. The limit of changes keeps that
  small.
- In the log of the database you see a comment such as `/*3f9a0c12de45*/` after the name of a table. It names the shape of
  the table, so a server never uses a statement that it prepared for an older shape.
- A column can become longer, or a bigger number. It cannot turn from text into a number: add a new column for that.
- The key of a table does not change, and a relation does not move to another table.
- The list of a view in the admin asks the question a few times: for the rows, for how many there are, and for each filter
  beside them. Is that slow? Make it a summary table.
- Not there yet: indexes that sort down (`desc`) and `gist` indexes. The spec has a place for them, and the editor
  refuses them with a clear text.
- The check for a formula that somebody changed by hand starts anew after an update of the database server, because the
  new version may write the same formula in another way. The next change of the table notes the new text.
- `check` reads a view, it does not compare its question. A view that somebody made anew by hand comes back with
  `change_query`.
- A view of PostgreSQL 14 or older reads its tables with the rights of the login that made it.
- A trigger you wrote by hand is not looked at. The two of rustango are [here](#let-the-database-write-by-itself). If it names a column you drop, it breaks.
- `choices` are checked by forms, REST and the runtime model. A program that writes to the database by itself can store
  another text. Use a check to stop that too. The same is true for validators. A new one checks what is written from then
  on, not the rows that are there.

## Backups and `manage` commands

- Back up the database as you always do. The tables, the specs and the history are all in it.
- `manage dumpdata` and `loaddata` leave the tables of the crate out: `dyn_table`, `dyn_change`, `dyn_import`, `dyn_upload`,
  `dyn_refresh` and `dyn_function`. A spec without its table would promise something that is not there.
- `manage flush` does not empty them, for the same reason.
- `makemigrations` and `dbmigrate make` do not see the tables your users made. They will never write a migration that
  drops one.

## Try the examples

Each one is a small program that makes a SQLite file, so you need no server:

```bash
cd crates/rustango-dynmodels
cargo run --example create_table --features sqlite,tables
cargo run --example link_tables --features sqlite,tables
cargo run --example change_table --features sqlite,tables
cargo run --example calculate --features sqlite,tables
cargo run --example join_tables --features sqlite,tables
cargo run --example import_csv --features sqlite,tables
cargo run --example summary_table --features sqlite,tables
cargo run --example console --features sqlite,admin-staff,schedules
```

[Read their code](https://github.com/ujeenet/rustango/tree/main/crates/rustango-dynmodels/examples).
