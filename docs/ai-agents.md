# Using AI agents with Rustango

This page helps your AI coding tool write correct Rustango code. It shows where
an agent finds facts that fit your version, what to put in your `AGENTS.md`, and
the mistakes agents make most often. No cargo feature is needed. Other names
people search for: AI guide, coding assistant, `llms.txt`, Copilot, Claude Code,
Cursor.

An AI model learned from old pages. It may know an old version of Rustango, or
only guess from other frameworks. Think of a new colleague who read a book about
your city ten years ago: friendly, quick, and sometimes in the wrong street. Give
them today's map.

> **This page or the [MCP server](mcp.md)?** This page helps an agent *write*
> your app. The MCP server lets an agent *use* your app while it runs, for
> example to look up an order.

### Where an agent finds correct facts

Best first:

1. **The cards inside the crate.** A *card* is one short Markdown page about one
   feature: when to use it, the cargo feature, a working example, options, errors
   and traps. The cards are in the folder `agents/` of the `rustango` package that
   cargo downloaded, so they always fit your version. They ship from 0.98.0 on.
2. **[`llms.txt`](https://github.com/ujeenet/rustango/blob/main/llms.txt).** One
   file that lists every card and every guide, with a line about each.
3. **The guides** on this site, and **docs.rs** for the exact types. Both have a
   version in the address: use the one from your `Cargo.lock`.

This prints the folder of the cards (it needs [`jq`](https://jqlang.org)):

```bash
dir=$(cargo metadata --format-version 1 \
  | jq -r '.packages[] | select(.name == "rustango") | .manifest_path | rtrimstr("Cargo.toml")')
ls "${dir}agents"
```

And this prints your version:

```bash
cargo tree -i rustango --depth 0
```

### A text for your AGENTS.md

`AGENTS.md` is a file in the root of your project that many AI tools read before
they start. Paste this block into it:

```markdown
## Rustango

This project uses the Rust web framework `rustango`. Find the version in
`Cargo.lock` and write code for that version.

- Before you use a feature, read its card: `agents/<feature>.md` in the folder of
  the `rustango` package. Find the folder with `cargo metadata --format-version 1`.
  Index: https://github.com/ujeenet/rustango/blob/main/llms.txt
- Use the ORM, not SQL strings. For a table known only at run time use dynamic
  models (`rustango::dynmodel`, feature `dyn_models`).
- Never write or edit a migration for a model by hand. Change the model, run
  `cargo run -- dbmigrate make`, read the new file, run `cargo run -- dbmigrate apply`.
- Make new files with the generators: `cargo run -- startapp`, `make:viewset`,
  `make:serializer`, `make:job`, `make:test`.
- Before you finish, run `cargo run -- check` and the tests.
- If a function does not exist, look it up in the card or on docs.rs. Don't guess.
```

Claude Code reads `CLAUDE.md`. You need no second copy: put this one line in it,
and it takes in the other file.

```markdown
@AGENTS.md
```

### Mistakes agents make, and what to do instead

| The agent writes | Better |
|---|---|
| `format!("SELECT * FROM {table}")` for a table the user made | A [dynamic model](runtime-models.md): it reads the columns and refuses a wrong name |
| Raw SQL for a join, a count or an upsert | The [ORM](orm.md) has them, and they run on all three databases |
| Reads a counter, adds one, saves it | One `UPDATE` with [`F("views") + 1`](orm.md#atomic-increments-no-read-modify-write-race); two requests at once lose nothing |
| A migration file for a new column, or `ALTER TABLE` | Change the model, then [`dbmigrate make`](migrations-v2.md) |
| `makemigrations` in a new project | New projects use engine v2: `dbmigrate make`. The old verb refuses and says so |
| `Post::find(..)` fails with "no function named `find`" | Add `use rustango::prelude::*;` |
| `save` on a new row whose `String` key it set itself | `insert`: [`save` updates](models.md#save-vs-insert) when the key is not `Auto` |
| Five handlers for list, create, read, update, delete | One [ViewSet](viewsets.md) |
| `axum::Json` in an API handler | `rustango::http::Json`: a broken body then answers in the app's [error format](api-conventions.md#one-error-format) |
| `ApiError::internal(e.to_string())` | `ApiError::logged(..)`: the cause goes to the log, not to the client |
| `tokio::spawn` for a mail | A [job](jobs.md): it survives a restart and is tried again |
| A mail inside `atomic` | After the commit: a rollback cannot call back a mail. See [transactions](transactions.md) |
| An `org_id` column and a filter in every query | [Tenancy](tenancy.md), and the pool from the request: `t.pool()` |
| Waits for a signal after `save` | Saving sends none. Call [`send_post_save`](orm.md#signals) after it |
| A password in `config/*.toml` | An [environment variable](security.md#managing-secrets) such as `RUSTANGO__MAIL__SMTP_PASSWORD` |

### Check the work

The compiler finds a wrong column in `Post::status.eq(..)`, but not in
`.filter("status", ..)`: that one fails when the query runs. So ask your agent for
the typed form where the column is known, and for a test of each route. The
[test client](testing.md) needs no server.

And read the code before you merge it. The agent never gets the call at 3 a.m.
You do.

## See also

- [Common tasks](common-tasks.md): one line for each "how do I ..."
- [MCP server](mcp.md): let agents use your running app
- [Scaffolding](scaffolding.md): the files a new project starts with
- [Release notes](release-notes.md): what is new in each version
